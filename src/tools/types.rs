//! Core tool types: execution context, results, and the [`Tool`] trait.

use std::collections::HashMap;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::AskQueue;
use crate::providers::{FunctionDefinition, ToolResult};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillTrust {
    /// Community / untrusted skill — read-only (non-privileged) tools only.
    Community = 0,
    /// Installed / trusted skill — full tool access.
    #[default]
    Trusted = 1,
}

/// A unique identifier for a tool
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ToolId(pub String);

impl ToolId {
    /// Create a new tool ID
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }
}

impl std::fmt::Display for ToolId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Why a tool call naming an execution backend was refused.
///
/// Shared so three tools describe the same failure the same way — and so the
/// message always names what *is* available, which is what makes the next call
/// right rather than another guess.
pub fn execution_backend_error(available: &[String], name: &str) -> String {
    if available.is_empty() {
        format!(
            "no execution backends are configured, so '{name}' does not exist; this command can \
             only run locally"
        )
    } else {
        format!("no execution backend named '{name}'; configured: {}", available.join(", "))
    }
}

/// Identity fields: who is calling the tool.
#[derive(Debug, Clone, Default)]
pub struct ToolIdentity {
    /// The user ID executing the tool
    pub user_id: String,
    /// The conversation ID
    pub conversation_id: String,
    /// Identifier of the sender/user that triggered the invocation.
    pub sender_id: Option<String>,
}

/// Sandbox / execution environment: where and how the tool runs.
#[derive(Debug, Clone)]
pub struct ToolSandbox {
    /// The working directory for file operations
    pub working_directory: std::path::PathBuf,
    /// Environment variables
    pub environment: HashMap<String, String>,
    /// Timeout for tool execution
    pub timeout: Duration,
    /// Allowed paths for file operations (if empty, no restrictions)
    pub allowed_paths: Vec<std::path::PathBuf>,
    /// Allowed commands for shell execution (if empty, no restrictions)
    pub allowed_commands: Vec<String>,
    /// Whether the tool is being executed in a sandbox
    pub sandboxed: bool,
    /// Maximum memory allowed for child processes in bytes (if sandboxed)
    pub memory_limit: Option<usize>,
    /// Maximum CPU time in seconds (if sandboxed)
    pub cpu_limit: Option<u64>,
    /// Maximum number of open file descriptors
    pub fd_limit: Option<u64>,
    /// Maximum process count (for preventing fork bombs)
    pub process_limit: Option<u64>,
    /// Root directory for file operations (workspace boundary). `None` means
    /// the process-default workspace dir, resolved on first read — building a
    /// sandbox must not require an installed path root.
    pub(crate) workspace_root: Option<std::path::PathBuf>,
    /// The owning agent's own workspace, when known.
    ///
    /// Differs from `workspace_root` for delegated children, whose
    /// `workspace_root` is the per-task scratch dir inside the delegation
    /// tree while their reports still belong in the owning agent's
    /// workspace. Falls back to `workspace_root` when unset.
    pub agent_workspace: Option<std::path::PathBuf>,
    /// When true, file operations are restricted to `workspace_root`.
    pub workspace_only: bool,
    /// When true, the kernel fence around command tools also denies outbound
    /// network. Carried here (from the agent config) because the fence is
    /// built per tool call.
    pub fence_network: bool,
    /// Whether the Linux runner builds a private filesystem view (read-only
    /// root, private `/tmp`) around fenced command tools. Carried here (from
    /// the agent config) because the fence is built per tool call; every
    /// non-Linux runner ignores it.
    pub fence_namespaces: crate::tools::process_runner::NamespacePosture,
    /// Optional allowlist of plugin tool prefixes/names.
    pub plugin_allowlist: Option<Vec<String>>,
    /// The named places a command may be sent to instead of this machine,
    /// carried here (from the agent config) because the choice is made per tool
    /// call. Empty means every command runs locally, where the kernel enforces
    /// the write fence — which is what every deployment got before this existed.
    pub execution_backends: HashMap<String, crate::gateway::config::ExecutionBackendConfig>,
}

impl Default for ToolSandbox {
    fn default() -> Self {
        Self {
            working_directory: std::env::current_dir()
                .unwrap_or_else(|_| std::path::PathBuf::from(".")),
            environment: default_tool_environment(),
            timeout: Duration::from_secs(30),
            allowed_paths: Vec::new(),
            allowed_commands: Vec::new(),
            sandboxed: false,
            memory_limit: None,
            cpu_limit: None,
            fd_limit: None,
            process_limit: None,
            workspace_root: None,
            agent_workspace: None,
            workspace_only: true,
            fence_network: false,
            fence_namespaces: crate::tools::process_runner::NamespacePosture::Auto,
            plugin_allowlist: None,
            execution_backends: HashMap::new(),
        }
    }
}

/// Model metadata carried on the context for gating decisions.
#[derive(Debug, Clone)]
pub struct ToolModel {
    /// Name of the LLM model driving the current invocation.
    pub model_name: Option<String>,
    /// Name of the LLM provider driving the current invocation.
    pub provider_name: Option<String>,
    /// Minimum trust level from active skills.
    pub skill_trust: SkillTrust,
}

impl Default for ToolModel {
    fn default() -> Self {
        Self {
            model_name: None,
            provider_name: None,
            skill_trust: SkillTrust::Trusted,
        }
    }
}

/// A ceiling on the trust level the rest of a turn may run under, shared between
/// the agent that owns the turn and the tools that can lower it.
///
/// Loading a `Community`-trust skill lowers the ceiling; the next `ToolContext`
/// the agent builds carries it, and [`crate::tools::registry::ToolRegistry`]
/// withholds privileged tools from anyone below `Trusted`. It only ever lowers
/// within a turn — the agent resets it when the next turn begins.
#[derive(Debug, Clone)]
pub struct SkillTrustCeiling(std::sync::Arc<std::sync::atomic::AtomicU8>);

impl SkillTrustCeiling {
    /// Wrap a value shared with whoever owns the turn.
    pub fn new(shared: std::sync::Arc<std::sync::atomic::AtomicU8>) -> Self {
        Self(shared)
    }

    /// Lower the ceiling to `trust` when that is stricter than the current
    /// value. Never raises it: one community skill in a turn is enough.
    pub fn lower_to(&self, trust: SkillTrust) {
        self.0
            .fetch_min(trust as u8, std::sync::atomic::Ordering::Relaxed);
    }

    /// The ceiling as it stands.
    pub fn get(&self) -> SkillTrust {
        match self.0.load(std::sync::atomic::Ordering::Relaxed) {
            0 => SkillTrust::Community,
            _ => SkillTrust::Trusted,
        }
    }

    /// Raise the ceiling back to `Trusted`, for the start of a fresh turn.
    pub fn reset(&self) {
        self.0
            .store(SkillTrust::Trusted as u8, std::sync::atomic::Ordering::Relaxed);
    }
}

/// The execution context for a tool
///
/// Groups fields into three sub-structs for construction ergonomics:
/// A provider handle carried on the tool context, so a tool that needs to talk
/// to the vendor directly — `image_generate`, `tts`, `stt` — uses the
/// *configured* provider and its credential instead of reading an environment
/// variable of its own.
///
/// A newtype because `ToolContext` derives `Debug` and [`Provider`] does not;
/// a debug dump wants the provider's name, not its internals.
#[derive(Clone)]
pub struct MediaProvider(std::sync::Arc<dyn crate::providers::Provider>);

impl MediaProvider {
    /// Wrap a provider.
    pub fn new(provider: std::sync::Arc<dyn crate::providers::Provider>) -> Self {
        Self(provider)
    }

    /// The provider itself.
    pub fn provider(&self) -> &std::sync::Arc<dyn crate::providers::Provider> {
        &self.0
    }
}

impl std::fmt::Debug for MediaProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("MediaProvider")
            .field(&self.0.name())
            .finish()
    }
}

/// - `identity`: who is making the call (`user_id`, `conversation_id`, etc.)
/// - `sandbox`: execution environment (working directory, timeouts, limits)
/// - `model`: LLM / policy metadata (model name, capabilities, trust)
///
/// Common identity fields are accessible via `Deref` — `ctx.user_id` still
/// works. Sandbox fields have convenience accessors: `ctx.working_directory()`.
#[derive(Debug, Clone, Default)]
pub struct ToolContext {
    /// Identity fields (who is calling the tool)
    pub identity: ToolIdentity,
    /// Sandbox / execution environment
    pub sandbox: ToolSandbox,
    /// Model / policy metadata
    pub model: ToolModel,
    /// Active delegation scope, when this tool call runs inside a delegated
    /// child agent.  `None` for ordinary top-level conversations.
    pub delegation: Option<crate::delegation::DelegationScope>,
    /// Ask queue for the `ask_user` clarification tool. `None` in contexts
    /// with no interactive human (goals build their own context and skip it).
    pub ask_queue: Option<Arc<AskQueue>>,
    /// Approval queue, so a command the fence refused can ask whether to run
    /// outside it. Attached wherever the ask queue is.
    pub approval_queue: Option<Arc<crate::tools::approval::ApprovalQueue>>,
    /// Shared ceiling a tool may lower when it loads a skill with less trust
    /// than the turn started with. `None` in contexts built outside an agent
    /// turn (tests, one-off tool use), where nothing can lower it.
    pub skill_trust_ceiling: Option<SkillTrustCeiling>,
    /// The configured provider, for the tools that generate media.
    ///
    /// `None` outside an agent turn — a test or a one-off tool use has no
    /// router — and those tools then say so rather than reaching for an
    /// environment variable, which is what they used to do.
    pub media_provider: Option<MediaProvider>,
    /// What this turn's agent allows the mobile control tools to do without
    /// asking. `None` outside an agent turn, where the default posture
    /// applies: ask when a human is reachable, and run without asking when
    /// one is not.
    pub mobile: Option<crate::config::MobileControlConfig>,
    /// The running turn's steering handle, when there is one.
    ///
    /// A tool that waits on a person has to notice them typing at the agent
    /// rather than pressing a button: the answer and the steer are the same
    /// wait, and a steer left in the controller would arrive only after the
    /// tool returned. `None` outside an agent turn, where nothing can steer.
    pub steers: Option<Arc<crate::acp::ExecutionController>>,
    /// The turn whose trace this tool call belongs to.
    ///
    /// A tool that makes a decision worth replaying — the computer ladder's
    /// rung, effect and occluder — files it here instead of only in its
    /// result text, so the decision survives into `full.json`. `None` outside
    /// an agent turn (tests, one-off tool use), where there is no turn to
    /// trace.
    pub trace: Option<Arc<dyn TurnTrace>>,
    /// The registry's capability tiers, for the one tool that reads and opens
    /// them (`list_capabilities`).
    ///
    /// Attached by the agent that owns the registry, not carried in by the
    /// caller: the groups are a property of this host's tool sets. `None`
    /// outside an agent turn, where there is nothing tiered and asking would
    /// have no subject.
    pub tiering: Option<Arc<crate::tools::tiering::ToolTiering>>,
    /// The desktop approval this call runs under, when it runs under one.
    ///
    /// The desktop adapter drives the screen by calling other tools
    /// (`applescript`, `macos_desktop_control`) through the registry. Those now
    /// advertise `requires_approval`, so an inner call that carried a bare
    /// default context would be refused by the very gate the outer call just
    /// passed — one approval would buy nothing on macOS.
    ///
    /// This is that approval, carried down. It is set by the layer a person
    /// actually answered (`computer`, or `computer.run`'s own request) and read
    /// by the inner call, which is why it names the tool and turn it came
    /// from: an audit can tell "approved as part of `computer`" apart from "a
    /// model called `applescript` directly", and the latter still asks.
    ///
    /// `None` everywhere else, including every entry point that has not
    /// approved anything yet.
    pub desktop_grant: Option<DesktopGrant>,
    /// Tools this turn's agent may use, when the deployment narrowed them.
    ///
    /// `None` means "no per-agent narrowing" and the registry's ordinary gates
    /// decide. `Some` is an allowlist enforced in two places: the advertised
    /// toolset (`ToolRegistry::is_excluded`) and the per-call gate
    /// (`ToolRegistry::run_gate`). Both are needed — hiding a schema stops the
    /// model from choosing a tool, but a model that names one anyway must still
    /// be refused.
    ///
    /// Set from [`AgentConfig::allowed_tools`](crate::agent::AgentConfig) when
    /// the agent builds its tool context, so a delegated child inherits the
    /// parent's narrowing through the context it is handed.
    pub allowed_tools: Option<Arc<Vec<String>>>,
    /// Whether this turn runs on the *indexed* tool surface
    /// (`tool_search` / `tool_describe` / `tool_call`) rather than a flat
    /// manifest.
    ///
    /// Set by the agent when the manifest crossed the tripwire in
    /// [`crate::tools::tool_search::should_degrade`]. It gates two things:
    /// the bridge tools are only advertised when it is set (so they never
    /// appear beside a full manifest), and a `tool_call` on a bridge tool is
    /// only permitted when it is set. `false` by default — every ordinary
    /// deployment keeps the flat surface.
    pub indexed_tools: bool,
    /// This agent's own narrowing of the gateway permission posture, when the
    /// deployment gave it one.
    ///
    /// `None` means the gateway's `[permissions]` block decides alone. When
    /// set it can only *tighten* the outcome: a stricter mode plus extra
    /// `deny`/`ask` rules, never an `allow` — see
    /// [`AgentPermissions`](crate::tools::AgentPermissions) for why. This is
    /// the per-seat half of the permission surface, the counterpart of
    /// `allowed_tools`.
    pub agent_permissions: Option<Arc<crate::tools::AgentPermissions>>,
}

/// An approval to drive the desktop, inherited by the adapter's inner calls.
///
/// Deliberately not a boolean: the fields are what make the inherited approval
/// auditable and bounded. A grant names the tool the person answered for, so a
/// log line can say which decision covered the step, and the turn it belongs
/// to, so a grant cannot be carried from one conversation into another.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopGrant {
    /// The tool whose approval this is — `computer`, `computer_run`, or a
    /// desktop platform tool reached directly.
    pub approved_tool: String,
    /// The conversation that approval was given in.
    ///
    /// An inner call in a *different* conversation does not inherit it: the
    /// person in that conversation never saw the question.
    pub conversation_id: String,
}

tokio::task_local! {
    /// The desktop approval the current task runs under.
    ///
    /// Task-local rather than a field on the adapter, which is one shared
    /// object serving every conversation: a grant stored on it would be
    /// readable by whichever task happened to run next. Scoping it to the task
    /// is what makes "this step's inner call" mean one thing.
    ///
    /// Read by [`crate::tools::registry::ToolRegistry`] when an inner desktop
    /// call would otherwise need its own approval — see
    /// [`ToolContext::desktop_grant`].
    static DESKTOP_GRANT: DesktopGrant;
}

/// Run `f` with `grant` in scope, so the desktop calls it makes inherit it.
///
/// Nesting keeps the innermost grant: a subtask that legitimately holds its own
/// grant does not lose it to the caller's.
pub async fn with_desktop_grant<F, T>(grant: DesktopGrant, f: F) -> T
where
    F: std::future::Future<Output = T>,
{
    DESKTOP_GRANT.scope(grant, f).await
}

/// The grant in scope for the current task, if any.
pub fn current_desktop_grant() -> Option<DesktopGrant> {
    DESKTOP_GRANT.try_with(|grant| grant.clone()).ok()
}

impl DesktopGrant {
    /// A grant from the tool a person answered for, in the conversation it was
    /// given in.
    pub fn new(approved_tool: impl Into<String>, conversation_id: impl Into<String>) -> Self {
        Self {
            approved_tool: approved_tool.into(),
            conversation_id: conversation_id.into(),
        }
    }

    /// Whether this grant covers a call being made in `conversation_id`.
    pub fn covers(&self, conversation_id: &str) -> bool {
        self.conversation_id == conversation_id
    }
}

/// The part of a turn an independently-invoked tool may write to.
///
/// Kept as a trait because the collector lives behind `&mut` in the agent
/// loop: a tool runs inside it and cannot borrow it, so it holds this instead.
pub trait TurnTrace: Send + Sync + std::fmt::Debug {
    /// File one computer-use step against the current round.
    fn record_action(&self, rec: &crate::observe::ActionTraceEvent);

    /// The turn this trace belongs to.
    ///
    /// A tool that starts something outliving the call — a whole desktop run —
    /// stamps it with this, so the record it leaves behind can be found from
    /// the turn later. Empty when the trace has no turn to name, which is the
    /// signal a caller should treat as "not inside a turn".
    fn turn_id(&self) -> &str {
        ""
    }
}

/// Allowed environment variables that are safe to forward to child processes.
///
/// This whitelist avoids leaking secrets such as API keys into shell and other
/// subprocess executions while preserving common system variables required by
/// most programs.
const ALLOWED_ENV_VARS: &[&str] = &[
    "PATH", "HOME", "USER", "SHELL", "LANG", "LC_ALL", "LC_CTYPE", "TMPDIR", "TERM", "TZ",
];

/// Build a whitelisted environment map from the current process environment.
fn default_tool_environment() -> HashMap<String, String> {
    std::env::vars()
        .filter(|(k, _)| ALLOWED_ENV_VARS.contains(&k.as_str()))
        .collect()
}

impl std::ops::Deref for ToolContext {
    type Target = ToolIdentity;
    fn deref(&self) -> &Self::Target {
        &self.identity
    }
}

impl ToolContext {
    /// Convenience accessors for commonly-used sandbox fields.
    pub fn working_directory(&self) -> &std::path::PathBuf {
        &self.sandbox.working_directory
    }
    pub fn environment(&self) -> &HashMap<String, String> {
        &self.sandbox.environment
    }
    pub fn timeout(&self) -> Duration {
        self.sandbox.timeout
    }
    pub fn sandboxed(&self) -> bool {
        self.sandbox.sandboxed
    }
    pub fn allowed_paths(&self) -> &[std::path::PathBuf] {
        &self.sandbox.allowed_paths
    }
    pub fn allowed_commands(&self) -> &[String] {
        &self.sandbox.allowed_commands
    }
    /// The workspace boundary, resolving the process default on first read.
    pub fn workspace_root(&self) -> std::path::PathBuf {
        self.sandbox
            .workspace_root
            .clone()
            .unwrap_or_else(crate::dirs::workspace_data_dir)
    }
    pub fn workspace_only(&self) -> bool {
        self.sandbox.workspace_only
    }
    /// Whether the fence around this agent's command tools denies network.
    pub fn fence_network(&self) -> bool {
        self.sandbox.fence_network
    }
    /// Whether the Linux runner builds a namespace view around fenced
    /// command tools.
    /// The backend a tool call named, or `None` when the named one does not
    /// exist — which the caller reports rather than falling back to local,
    /// because a request that meant to run somewhere else and quietly ran here
    /// would be answering a different question.
    pub fn execution_backend(
        &self,
        name: &str,
    ) -> Option<crate::tools::process_runner::ExecutionBackend> {
        self.sandbox
            .execution_backends
            .get(name)
            .map(crate::tools::process_runner::ExecutionBackend::from)
    }

    /// The backend names this agent may ask for, for an error that lists them.
    pub fn execution_backend_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.sandbox.execution_backends.keys().cloned().collect();
        names.sort();
        names
    }

    pub fn fence_namespaces(&self) -> crate::tools::process_runner::NamespacePosture {
        self.sandbox.fence_namespaces
    }
    pub fn memory_limit(&self) -> Option<usize> {
        self.sandbox.memory_limit
    }
    pub fn cpu_limit(&self) -> Option<u64> {
        self.sandbox.cpu_limit
    }
    pub fn fd_limit(&self) -> Option<u64> {
        self.sandbox.fd_limit
    }
    pub fn process_limit(&self) -> Option<u64> {
        self.sandbox.process_limit
    }
    pub fn plugin_allowlist(&self) -> Option<&[String]> {
        self.sandbox.plugin_allowlist.as_deref()
    }

    /// The registry's capability tiers, when this context is inside an agent
    /// turn.
    pub fn tiering(&self) -> Option<&crate::tools::tiering::ToolTiering> {
        self.tiering.as_deref()
    }

    /// Create a new tool context
    pub fn new(user_id: impl Into<String>, conversation_id: impl Into<String>) -> Self {
        Self {
            identity: ToolIdentity {
                user_id: user_id.into(),
                conversation_id: conversation_id.into(),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// Set the workspace root directory
    /// Set workspace root
    pub fn with_workspace_root(mut self, path: impl Into<std::path::PathBuf>) -> Self {
        self.sandbox.workspace_root = Some(path.into());
        self
    }

    /// Carry down a desktop approval this call runs under.
    ///
    /// Set by the layer a person answered for, read by the desktop adapter's
    /// inner calls. See [`DesktopGrant`].
    pub fn with_desktop_grant(mut self, grant: DesktopGrant) -> Self {
        self.desktop_grant = Some(grant);
        self
    }

    /// Narrow this call's tool surface to an allowlist.
    ///
    /// An empty list is stored as `None` — see
    /// [`ToolContext::allowed_tools`] for why an empty list means "not
    /// narrowed" rather than "nothing allowed".
    pub fn with_allowed_tools(mut self, tools: Vec<String>) -> Self {
        self.allowed_tools = if tools.is_empty() {
            None
        } else {
            Some(Arc::new(tools))
        };
        self
    }

    /// Attach this agent's permission narrowing.
    ///
    /// An empty narrowing clears the field — same reasoning as
    /// [`Self::with_allowed_tools`]: an empty posture is an unconfigured one,
    /// not "deny nothing and ask nothing", which is already the default.
    pub fn with_agent_permissions(mut self, perms: crate::tools::AgentPermissions) -> Self {
        self.agent_permissions = if perms.is_empty() {
            None
        } else {
            Some(Arc::new(perms))
        };
        self
    }

    /// Whether this context permits `name`, ignoring every other gate.
    ///
    /// The cheap half of the allowlist: `true` when nothing narrowed the
    /// surface, or when `name` is on it.
    pub fn permits_tool(&self, name: &str) -> bool {
        match &self.allowed_tools {
            None => true,
            Some(allowed) => allowed.iter().any(|t| t == name),
        }
    }

    /// Whether the indexed tool surface is in use (see
    /// [`ToolContext::indexed_tools`]).
    pub fn indexed_tools(&self) -> bool {
        self.indexed_tools
    }

    /// Turn on the indexed tool surface for this context.
    pub fn with_indexed_tools(mut self, enabled: bool) -> Self {
        self.indexed_tools = enabled;
        self
    }

    /// Set the owning agent's own workspace (see [`ToolSandbox::agent_workspace`]).
    pub fn with_agent_workspace(mut self, path: impl Into<std::path::PathBuf>) -> Self {
        self.sandbox.agent_workspace = Some(path.into());
        self
    }

    /// Add one variable to the environment handed to this context's commands.
    ///
    /// The shell tool clears the environment and re-adds only the allowlisted
    /// names, so a variable set here is the *only* way a command such as `curl`
    /// sees it (a proxy, for instance). Last write wins.
    pub fn with_environment_var(
        mut self,
        key: impl Into<String>,
        value: impl Into<String>,
    ) -> Self {
        self.sandbox.environment.insert(key.into(), value.into());
        self
    }

    /// Set workspace-only mode (restrict file ops to workspace_root)
    pub fn with_workspace_only(mut self, enabled: bool) -> Self {
        self.sandbox.workspace_only = enabled;
        self
    }

    /// Deny outbound network in the kernel fence for this context's commands.
    pub fn with_fence_network(mut self, enabled: bool) -> Self {
        self.sandbox.fence_network = enabled;
        self
    }

    /// Set the namespace-view posture for the Linux fence (carried through to
    /// `WriteFence`; ignored by every other runner).
    /// Carry the named execution backends onto the tool context.
    pub fn with_execution_backends(
        mut self,
        backends: HashMap<String, crate::gateway::config::ExecutionBackendConfig>,
    ) -> Self {
        self.sandbox.execution_backends = backends;
        self
    }

    pub fn with_fence_namespaces(
        mut self,
        posture: crate::tools::process_runner::NamespacePosture,
    ) -> Self {
        self.sandbox.fence_namespaces = posture;
        self
    }

    /// Set the minimum skill trust level (controls which tools are exposed).
    pub fn with_skill_trust(mut self, trust: SkillTrust) -> Self {
        self.model.skill_trust = trust;
        self
    }

    /// Attach the turn's skill-trust ceiling, so a tool that loads a
    /// community-trust skill can lower it for the rest of the turn.
    /// Carry the configured provider onto the context, for the media tools.
    pub fn with_media_provider(
        mut self,
        provider: std::sync::Arc<dyn crate::providers::Provider>,
    ) -> Self {
        self.media_provider = Some(MediaProvider::new(provider));
        self
    }

    /// The configured provider, when this context has one.
    pub fn media_provider(&self) -> Option<&std::sync::Arc<dyn crate::providers::Provider>> {
        self.media_provider.as_ref().map(MediaProvider::provider)
    }

    pub fn with_skill_trust_ceiling(mut self, ceiling: SkillTrustCeiling) -> Self {
        self.skill_trust_ceiling = Some(ceiling);
        self
    }

    /// The turn's skill-trust ceiling, when one is attached.
    pub fn skill_trust_ceiling(&self) -> Option<&SkillTrustCeiling> {
        self.skill_trust_ceiling.as_ref()
    }

    /// Set the model name for model-based tool gating.
    pub fn with_model_name(mut self, model: impl Into<String>) -> Self {
        self.model.model_name = Some(model.into());
        self
    }

    /// Set the provider name for provider-based tool gating.
    pub fn with_provider_name(mut self, provider: impl Into<String>) -> Self {
        self.model.provider_name = Some(provider.into());
        self
    }

    /// Set the sender identifier for sender-based tool gating.
    pub fn with_sender_id(mut self, sender: impl Into<String>) -> Self {
        self.identity.sender_id = Some(sender.into());
        self
    }

    /// Set an allowlist of plugin tool prefixes/names.
    pub fn with_plugin_allowlist(mut self, allowlist: Vec<String>) -> Self {
        self.sandbox.plugin_allowlist = Some(allowlist);
        self
    }

    /// Attach the active delegation scope for this tool call.
    pub fn with_delegation(mut self, scope: Option<crate::delegation::DelegationScope>) -> Self {
        self.delegation = scope;
        self
    }

    /// Attach the ask queue so `ask_user` can suspend for a human answer.
    pub fn with_ask_queue(mut self, queue: Arc<AskQueue>) -> Self {
        self.ask_queue = Some(queue);
        self
    }

    /// Attach the registry's capability tiers, so `list_capabilities` can
    /// report and open the optional tool groups.
    pub fn with_tiering(mut self, tiering: Arc<crate::tools::tiering::ToolTiering>) -> Self {
        self.tiering = Some(tiering);
        self
    }

    /// Attach the agent's mobile-control posture, so an irreversible tap can
    /// be decided from configuration rather than from a process global.
    pub fn with_mobile_control(mut self, mobile: crate::config::MobileControlConfig) -> Self {
        self.mobile = Some(mobile);
        self
    }

    /// Add a note the turn reads as soon as this tool returns.
    ///
    /// This is how a tool that blocked on a person reports what they said
    /// while it waited: a steer sent during that wait would otherwise sit in
    /// the controller's queue, which is drained only *between* tool calls, and
    /// reach the model after the tool's own result. The loop drains these
    /// before that result, so the remark reads as part of the wait.
    pub fn note(&self, text: impl Into<String>) {
        if let Some(controller) = self.steers.as_ref() {
            // Not the controller's queue: that belongs to the next iteration.
            // This rides on the controller only so the loop can find it, and
            // is taken out before anything else looks.
            controller.note(text);
        }
    }

    /// Take every note added since the last call, oldest first.
    pub fn drain_notices(&self) -> Vec<String> {
        match self.steers.as_ref() {
            Some(controller) => controller.drain_notices(),
            None => Vec::new(),
        }
    }

    /// Attach the running turn's controller, so a tool that waits on a person
    /// can also notice them typing.
    pub fn with_steers(mut self, controller: Option<Arc<crate::acp::ExecutionController>>) -> Self {
        self.steers = controller;
        self
    }

    /// Attach the running turn's trace, so a tool that makes a replayable
    /// decision can file it.
    pub fn with_trace(mut self, trace: Option<Arc<dyn TurnTrace>>) -> Self {
        self.trace = trace;
        self
    }

    /// This turn's mobile-control posture, or the default one.
    pub fn mobile_control(&self) -> crate::config::MobileControlConfig {
        self.mobile.clone().unwrap_or_default()
    }

    /// Attach the approval queue so a command the fence refused can ask
    /// whether to run outside it (see `tools::escalation`).
    pub fn with_approval_queue(
        mut self,
        queue: Arc<crate::tools::approval::ApprovalQueue>,
    ) -> Self {
        self.approval_queue = Some(queue);
        self
    }

    /// The approval queue, when this context has one.
    pub fn approval_queue(&self) -> Option<&Arc<crate::tools::approval::ApprovalQueue>> {
        self.approval_queue.as_ref()
    }

    /// Set the working directory
    pub fn with_working_dir(mut self, path: impl Into<std::path::PathBuf>) -> Self {
        self.sandbox.working_directory = path.into();
        self
    }

    /// Set the timeout
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.sandbox.timeout = timeout;
        self
    }

    /// Add an allowed path
    pub fn allow_path(mut self, path: impl Into<std::path::PathBuf>) -> Self {
        self.sandbox.allowed_paths.push(path.into());
        self
    }

    /// Add an allowed command
    pub fn allow_command(mut self, command: impl Into<String>) -> Self {
        self.sandbox.allowed_commands.push(command.into());
        self
    }

    /// Set sandboxed mode
    pub fn with_sandboxed(mut self, sandboxed: bool) -> Self {
        self.sandbox.sandboxed = sandboxed;
        self
    }

    /// Set memory limit in bytes (only effective when sandboxed)
    pub fn with_memory_limit(mut self, bytes: usize) -> Self {
        self.sandbox.memory_limit = Some(bytes);
        self
    }

    /// Set CPU time limit in seconds (only effective when sandboxed)
    pub fn with_cpu_limit(mut self, seconds: u64) -> Self {
        self.sandbox.cpu_limit = Some(seconds);
        self
    }

    /// Set file descriptor limit (only effective when sandboxed)
    pub fn with_fd_limit(mut self, count: u64) -> Self {
        self.sandbox.fd_limit = Some(count);
        self
    }

    /// Set process limit for preventing fork bombs (only effective when
    /// sandboxed)
    pub fn with_process_limit(mut self, count: u64) -> Self {
        self.sandbox.process_limit = Some(count);
        self
    }

    /// Apply resource limits to the current process (Unix only)
    /// This should be called in a pre_exec hook before spawning the child
    /// process
    #[cfg(unix)]
    pub fn apply_resource_limits(&self) -> std::io::Result<()> {
        use std::io;

        // Only apply limits if sandboxed
        if !self.sandbox.sandboxed {
            return Ok(());
        }

        // Apply memory limit
        if let Some(memory_limit) = self.sandbox.memory_limit {
            // SAFETY: setrlimit is a standard POSIX syscall that modifies resource
            // limits for the current process. It is async-signal-safe and does not
            // access invalid memory.
            #[allow(unsafe_code)]
            unsafe {
                let limit = libc::rlimit {
                    rlim_cur: memory_limit as libc::rlim_t,
                    rlim_max: memory_limit as libc::rlim_t,
                };
                if libc::setrlimit(libc::RLIMIT_AS, &limit) != 0 {
                    return Err(io::Error::last_os_error());
                }
            }
        }

        // Apply CPU limit
        if let Some(cpu_limit) = self.sandbox.cpu_limit {
            // SAFETY: setrlimit is a standard POSIX syscall that modifies resource
            // limits for the current process. It is async-signal-safe and does not
            // access invalid memory.
            #[allow(unsafe_code)]
            unsafe {
                let limit = libc::rlimit {
                    rlim_cur: cpu_limit as libc::rlim_t,
                    rlim_max: cpu_limit as libc::rlim_t,
                };
                if libc::setrlimit(libc::RLIMIT_CPU, &limit) != 0 {
                    return Err(io::Error::last_os_error());
                }
            }
        }

        // Apply file descriptor limit
        if let Some(fd_limit) = self.sandbox.fd_limit {
            // SAFETY: setrlimit is a standard POSIX syscall that modifies resource
            // limits for the current process. It is async-signal-safe and does not
            // access invalid memory.
            #[allow(unsafe_code)]
            unsafe {
                let limit = libc::rlimit {
                    rlim_cur: fd_limit as libc::rlim_t,
                    rlim_max: fd_limit as libc::rlim_t,
                };
                if libc::setrlimit(libc::RLIMIT_NOFILE, &limit) != 0 {
                    return Err(io::Error::last_os_error());
                }
            }
        }

        // Apply process limit (NPROC)
        if let Some(process_limit) = self.sandbox.process_limit {
            // SAFETY: setrlimit is a standard POSIX syscall that modifies resource
            // limits for the current process. It is async-signal-safe and does not
            // access invalid memory.
            #[allow(unsafe_code)]
            unsafe {
                let limit = libc::rlimit {
                    rlim_cur: process_limit as libc::rlim_t,
                    rlim_max: process_limit as libc::rlim_t,
                };
                if libc::setrlimit(libc::RLIMIT_NPROC, &limit) != 0 {
                    return Err(io::Error::last_os_error());
                }
            }
        }

        Ok(())
    }

    /// Apply resource limits is a no-op on non-Unix platforms
    #[cfg(not(unix))]
    pub fn apply_resource_limits(&self) -> std::io::Result<()> {
        // Resource limits are not implemented for non-Unix platforms
        Ok(())
    }

    /// Get a human-readable summary of resource limits
    pub fn resource_limits_summary(&self) -> String {
        if !self.sandbox.sandboxed {
            return "No sandbox (no resource limits)".to_string();
        }

        let mut parts = vec!["Sandbox active".to_string()];

        if let Some(mem) = self.sandbox.memory_limit {
            parts.push(format!("Memory: {} MB", mem / 1024 / 1024));
        }
        if let Some(cpu) = self.sandbox.cpu_limit {
            parts.push(format!("CPU: {}s", cpu));
        }
        if let Some(fd) = self.sandbox.fd_limit {
            parts.push(format!("FDs: {}", fd));
        }
        if let Some(proc) = self.sandbox.process_limit {
            parts.push(format!("Processes: {}", proc));
        }

        if parts.len() == 1 {
            parts.push("No specific limits set".to_string());
        }

        parts.join(" | ")
    }

    /// Check if a path is allowed
    pub fn is_path_allowed(&self, path: &std::path::Path) -> bool {
        // The skills directory is writable from any context. It sits outside
        // every workspace, and it is where an agent authors a skill (`/learn`);
        // what lands there is checked by the skill guard when it loads, not by
        // this fence.
        //
        // Granted here rather than by adding it to `allowed_paths`, which looks
        // equivalent and is not: a non-empty allowlist switches the check below
        // into whitelist mode, so adding one path there *narrows* what is
        // writable to exactly that list — the workspace included.
        if path_is_within(path, &crate::dirs::skills_dir()) {
            return true;
        }

        // ── allowlist check ────────────────────────────────────────────────
        if !self.sandbox.allowed_paths.is_empty() {
            let path_canon = path.canonicalize().ok();
            let path_raw = path.to_path_buf();
            let in_allowlist = self.sandbox.allowed_paths.iter().any(|allowed| {
                // Try canonical comparison first (handles symlinks)
                if let Ok(ref ac) = allowed.canonicalize() {
                    if let Some(ref pc) = path_canon {
                        if pc.starts_with(ac) {
                            return true;
                        }
                    }
                }
                // Fallback to raw path comparison for non-existent paths
                path_raw.starts_with(allowed)
            });
            // When an allowlist is present it acts as a whitelist:
            // paths inside the allowlist are permitted, everything else is denied.
            return in_allowlist;
        }

        // ── workspace boundary check ──────────────────────
        if self.sandbox.workspace_only {
            let resolved = self.resolve_path(path);
            let resolved_canon = resolved.canonicalize().ok();
            let root_canon = self.workspace_root().canonicalize().ok();

            let within = if let (Some(ref rc), Some(ref wc)) = (resolved_canon, root_canon) {
                rc.starts_with(wc)
            } else {
                resolved.starts_with(self.workspace_root())
            };

            if !within {
                return false;
            }
        }

        true
    }

    /// Resolve a path relative to the workspace root.
    ///
    /// * Absolute paths are returned as-is (but still subject to
    ///   `is_path_allowed`).
    /// * Relative paths are joined with `workspace_root`.
    /// * `~` is expanded to the user's home directory.
    pub fn resolve_path(&self, path: &std::path::Path) -> std::path::PathBuf {
        // Expand tilde
        let expanded = if let Some(path_str) = path.to_str() {
            if path_str.starts_with("~/") || path_str == "~" {
                if let Some(home) = dirs::home_dir() {
                    let rest = &path_str[1..];
                    home.join(rest.trim_start_matches('/'))
                } else {
                    path.to_path_buf()
                }
            } else {
                path.to_path_buf()
            }
        } else {
            path.to_path_buf()
        };

        if expanded.is_absolute() {
            expanded
        } else {
            self.workspace_root().join(expanded)
        }
    }

    /// Check if a command is allowed
    pub fn is_command_allowed(&self, command: &str) -> bool {
        if self.sandbox.allowed_commands.is_empty() {
            return true;
        }
        let cmd = command.split_whitespace().next().unwrap_or(command);
        self.sandbox
            .allowed_commands
            .iter()
            .any(|allowed| allowed == cmd)
    }
}

/// A chunk emitted by a streaming tool execution.
///
/// Streaming tools can emit output, errors, and structured data incrementally
/// instead of buffering everything into a single [`ToolExecutionResult`].
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind", content = "payload")]
pub enum ToolExecutionChunk {
    /// Standard output / progress text.
    Output(String),
    /// Standard error / error text.
    Error(String),
    /// Structured data chunk.
    Data(Value),
    /// Stream completed successfully.
    Done,
}

/// The result of a tool execution
#[derive(Debug, Clone)]
pub struct ToolExecutionResult {
    /// Whether the execution was successful
    pub success: bool,
    /// The output data
    pub output: String,
    /// Error message if failed
    pub error: Option<String>,
    /// Additional structured data
    pub data: Option<Value>,
    /// Execution time
    pub execution_time: Duration,
}

impl Serialize for ToolExecutionResult {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::SerializeStruct;
        let mut state = serializer.serialize_struct("ToolExecutionResult", 5)?;
        state.serialize_field("success", &self.success)?;
        state.serialize_field("output", &self.output)?;
        state.serialize_field("error", &self.error)?;
        state.serialize_field("data", &self.data)?;
        state.serialize_field("execution_time", &self.execution_time.as_millis())?;
        state.end()
    }
}

impl<'de> Deserialize<'de> for ToolExecutionResult {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct Helper {
            success: bool,
            output: String,
            error: Option<String>,
            data: Option<Value>,
            execution_time: u64,
        }

        let helper = Helper::deserialize(deserializer)?;
        Ok(ToolExecutionResult {
            success: helper.success,
            output: helper.output,
            error: helper.error,
            data: helper.data,
            execution_time: Duration::from_millis(helper.execution_time),
        })
    }
}

impl std::fmt::Display for ToolExecutionResult {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.output)
    }
}

impl ToolExecutionResult {
    /// Create a successful result
    pub fn success(output: impl Into<String>) -> Self {
        Self {
            success: true,
            output: output.into(),
            error: None,
            data: None,
            execution_time: Duration::default(),
        }
    }

    /// Create an error result
    pub fn error(error: impl Into<String>) -> Self {
        Self {
            success: false,
            output: String::new(),
            error: Some(error.into()),
            data: None,
            execution_time: Duration::default(),
        }
    }

    /// Add structured data
    pub fn with_data(mut self, data: Value) -> Self {
        self.data = Some(data);
        self
    }

    /// Set execution time
    pub fn with_execution_time(mut self, duration: Duration) -> Self {
        self.execution_time = duration;
        self
    }

    /// Returns `true` if this is a successful result with no output content.
    pub fn is_empty(&self) -> bool {
        self.success && self.output.is_empty() && self.error.is_none()
    }

    /// Returns `true` if this result represents a failure.
    pub fn is_error(&self) -> bool {
        !self.success
    }

    /// Convert to a ToolResult for LLM response
    ///
    /// The structured `data` a tool produced is folded into `content`: every
    /// provider's tool message is a string, so a `data` object that stays in
    /// this struct never reaches the model. Dropping it is how a refusal's
    /// recovery hint, or the evidence saying which rung ran, became invisible
    /// to the very caller that had to decide what to do next.
    pub fn to_tool_result(self, tool_call_id: impl Into<String>) -> ToolResult {
        let mut content = if self.success {
            self.output
        } else {
            format!("Error: {}", self.error.unwrap_or_else(|| "Unknown error".to_string()))
        };
        if let Some(data) = self.data.as_ref() {
            if let Some(folded) = fold_tool_data(data) {
                content.push_str("\n[data] ");
                content.push_str(&folded);
            }
        }

        ToolResult {
            tool_call_id: tool_call_id.into(),
            role: crate::providers::Role::Tool,
            content,
            is_error: Some(!self.success),
        }
    }
}

/// Byte budget for the `data` folded into a tool message.
///
/// The evidence that matters (`rung`, `effect`, `delivery`, `retry`,
/// `recovery`, `tried`) is tens of bytes; the budget exists so that a bulky
/// payload — a UI tree, an OCR dump — cannot crowd the model's context.
const TOOL_DATA_FOLD_LIMIT: usize = 4_000;

/// Keys whose values are too large, or too structured, to inline in a tool
/// message. They stay in `data` for the UI and the traces; the model is told
/// the payload exists rather than handed a base64 screenshot.
const TOOL_DATA_ELIDED_KEYS: &[&str] = &[
    "screenshot_base64",
    "screenshot",
    "base64",
    "image_base64",
    "elements",
    "tree",
    "ui_tree",
];

/// Render the part of an oversized payload the caller cannot act without.
///
/// Only a UI tree has a meaningful summary: the elements that carry a value,
/// or that hold focus, or that just appeared — which is exactly the set a
/// caller uses to tell "the typing landed" from "it went nowhere". Everything
/// else stays a size placeholder, because a screenshot has no smaller honest
/// form.
fn summarise_payload(key: &str, data: &Value) -> Option<String> {
    let field = match key {
        "ui_tree" | "elements" | "tree" => data.get(key)?,
        _ => return None,
    };
    let elements: &[Value] = field.as_array()?;
    let mut lines: Vec<String> = Vec::new();
    collect_notable(elements, 0, &mut lines);
    if lines.is_empty() {
        return None;
    }
    let mut summary =
        format!("{key} — elements that carry a value, hold focus or are pressable, depth-first:");
    for line in lines {
        summary.push('\n');
        summary.push_str(&line);
    }
    Some(summary)
}

/// Depth-first walk collecting the elements whose state the caller can act on.
///
/// Bounded: a busy desktop has thousands of nodes, and this text is a hint
/// next to the outline, not a second copy of it.
fn collect_notable(elements: &[Value], depth: usize, lines: &mut Vec<String>) {
    const MAX_LINES: usize = 24;
    const MAX_DEPTH: usize = 12;
    for element in elements {
        if lines.len() >= MAX_LINES || depth > MAX_DEPTH {
            return;
        }
        let role = element.get("role").and_then(Value::as_str).unwrap_or("?");
        let label = element.get("label").and_then(Value::as_str);
        let value = element.get("value").and_then(Value::as_str);
        let focused = element.get("focused").and_then(Value::as_str) == Some("known_true")
            || element.get("focused") == Some(&Value::Bool(true));
        let notable = value.is_some_and(|v| !v.is_empty()) || focused;
        if notable {
            let mut line = format!("{}{role}", "  ".repeat(depth));
            if let Some(label) = label.filter(|l| !l.is_empty()) {
                line.push_str(&format!(" {label:?}"));
            }
            if let Some(value) = value.filter(|v| !v.is_empty()) {
                line.push_str(&format!(" = {value:?}"));
            }
            if focused {
                line.push_str(" [focused]");
            }
            lines.push(line);
        }
        if let Some(children) = element.get("children").and_then(Value::as_array) {
            collect_notable(children, depth + 1, lines);
        }
    }
}

/// Render structured tool data as text for the model.
///
/// Returns `None` when there is nothing worth saying — an empty object would
/// add noise to every tool message that carries one.
fn fold_tool_data(data: &Value) -> Option<String> {
    let elided: Vec<&str> = TOOL_DATA_ELIDED_KEYS
        .iter()
        .copied()
        .filter(|key| data.get(*key).is_some_and(|v| !v.is_null()))
        .collect();
    // Every field except the elided payloads is small and carried in full;
    // the byte budget below applies only to the oversized ones, so an
    // ordinary result never loses its `effect`/`rung` because a neighbouring
    // field was long.
    let mut out = String::new();
    let mut placeholders = Vec::new();
    let mut trimmed = data.clone();
    if let Some(obj) = trimmed.as_object_mut() {
        for key in &elided {
            if let Some(value) = obj.remove(*key) {
                let size = match &value {
                    Value::Array(arr) => format!("{} items", arr.len()),
                    Value::String(s) => format!("{} chars", s.chars().count()),
                    _ => "payload".to_string(),
                };
                placeholders.push(format!("{key}: {size} omitted"));
            }
        }
    }
    // Every field except the elided payloads is small and carried in full;
    // the byte budget below applies only to the oversized ones, so an
    // ordinary result never loses its `effect`/`rung` because a neighbouring
    // field was long.
    let masked = crate::secrets::mask_json_value(&trimmed);
    let rest = serde_json::to_string(&masked).ok()?;
    if rest != "{}" {
        out.push_str(&rest);
    }
    // The oversized fields are summarised, not dropped: a 4 KB UI tree is
    // worth a handful of *lines*, because the field's value — the only thing
    // that says whether typing landed — lives there and nowhere else in the
    // message. Dropping the tree whole meant a date picker's `1.0 / 15.0 /
    // 2024.0` never reached the model at all.
    for key in &elided {
        if let Some(summary) = summarise_payload(key, data) {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&summary);
        }
    }
    if !placeholders.is_empty() {
        out.push_str(&format!(" ({})", placeholders.join(", ")));
    }
    let rendered = crate::tools::head_tail_truncate(&out, TOOL_DATA_FOLD_LIMIT);
    if rendered.trim().is_empty() || rendered == "{}" {
        return None;
    }
    Some(rendered)
}

/// Trait for tools that can be executed by the agent
#[async_trait]
pub trait Tool: Send + Sync + 'static {
    /// Get the unique name of this tool
    fn name(&self) -> &str;

    /// Get a description of what this tool does
    fn description(&self) -> &str;

    /// Get the JSON schema for this tool's parameters
    fn parameters_schema(&self) -> Value;

    /// Execute the tool with the given arguments
    async fn execute(
        &self,
        args: Value,
        context: &ToolContext,
    ) -> crate::Result<ToolExecutionResult>;

    /// Execute the tool as a stream of incremental chunks.
    ///
    /// The default implementation calls [`execute`](Tool::execute) once and
    /// yields the resulting output/error/data as a single chunk sequence.
    /// Tools that produce incremental output (long-running shells, process
    /// runners, etc.) should override this to emit [`ToolExecutionChunk`]s
    /// as data becomes available.
    fn execute_stream<'a>(
        &'a self,
        args: Value,
        context: &'a ToolContext,
    ) -> Pin<Box<dyn tokio_stream::Stream<Item = ToolExecutionChunk> + Send + 'a>> {
        Box::pin(async_stream::stream! {
            match self.execute(args, context).await {
                Ok(result) => {
                    if !result.output.is_empty() {
                        yield ToolExecutionChunk::Output(result.output);
                    }
                    if let Some(error) = result.error {
                        yield ToolExecutionChunk::Error(error);
                    }
                    if let Some(data) = result.data {
                        yield ToolExecutionChunk::Data(data);
                    }
                }
                Err(e) => yield ToolExecutionChunk::Error(e.to_string()),
            }
        })
    }

    /// Check if this tool is available in the given context
    fn is_available(&self, _context: &ToolContext) -> bool {
        true
    }

    /// Whether the content filter should skip this tool's output.
    ///
    /// Override for tools whose output is not human-readable text
    /// (e.g. screenshot tools that return binary image data).
    fn skip_content_filter(&self) -> bool {
        false
    }

    /// Advertised capabilities for RBAC and SDK discovery.
    ///
    /// Defaults to a low-risk, uncategorized tool. Individual tools can
    /// override this to expose their real risk level and categories.
    fn capabilities(&self) -> crate::tools::sdk::ToolCapabilities {
        crate::tools::sdk::ToolCapabilities::default()
    }

    /// Get the timeout for this tool (defaults to context timeout)
    fn timeout(&self, context: &ToolContext) -> Duration {
        context.timeout()
    }

    /// Convert to a function definition for LLM providers
    fn to_function_definition(&self) -> FunctionDefinition {
        FunctionDefinition {
            name: self.name().to_string(),
            description: self.description().to_string(),
            parameters: self.parameters_schema(),
        }
    }
}

/// A boxed tool for storage
pub type BoxedTool = Box<dyn Tool>;
/// An atomically-reference-counted tool for shared storage
pub type SharedTool = Arc<dyn Tool>;

/// Whether `path` is inside `dir`, preferring a canonical comparison so a
/// symlinked root still matches and falling back to a raw prefix for paths that
/// do not exist yet — the same two-step the allowlist check uses.
fn path_is_within(path: &std::path::Path, dir: &std::path::Path) -> bool {
    match (path.canonicalize(), dir.canonicalize()) {
        (Ok(path), Ok(dir)) => path.starts_with(dir),
        _ => path.starts_with(dir),
    }
}

#[cfg(test)]
mod path_permission_tests {
    use super::*;

    /// The directory an agent authors skills in is outside every workspace, so
    /// nothing else would grant it.
    #[test]
    fn the_skills_directory_is_writable_from_any_context() {
        let target = crate::dirs::skills_dir()
            .join("release-notes")
            .join("SKILL.md");
        let ctx = ToolContext::new("user", "conv").with_workspace_root("/tmp/workspace");
        assert!(
            ctx.is_path_allowed(&target),
            "a skill could not be written to {}",
            target.display()
        );
    }

    /// And granting it must not have moved the fence for anything else.
    #[test]
    fn a_workspace_path_is_still_writable_and_elsewhere_is_not() {
        let ctx = ToolContext::new("user", "conv").with_workspace_root("/tmp");
        assert!(ctx.is_path_allowed(std::path::Path::new("/tmp/notes.md")));
        assert!(!ctx.is_path_allowed(std::path::Path::new("/etc/passwd")));
    }
}

#[cfg(test)]
mod tool_result_fold_tests {
    use super::*;
    use serde_json::json;

    /// The evidence a computer action computes only ever lived in `data`, and
    /// `to_tool_result` dropped it. The model now sees it.
    #[test]
    fn data_reaches_the_model_on_success() {
        let result = ToolExecutionResult::success("clicked").with_data(json!({
            "rung": "ax_action",
            "effect": "confirmed",
            "retry": "unsafe",
        }));
        let tool_result = result.to_tool_result("call-1");
        assert_eq!(tool_result.is_error, Some(false));
        assert!(tool_result.content.starts_with("clicked\n[data] "));
        assert!(
            tool_result.content.contains("\"rung\":\"ax_action\""),
            "{}",
            tool_result.content
        );
        assert!(tool_result.content.contains("\"retry\":\"unsafe\""));
    }

    /// A failure used to reach the model as `error` text only, losing the
    /// same evidence the success branch lost.
    #[test]
    fn data_reaches_the_model_on_failure_too() {
        let mut result = ToolExecutionResult::error("refused");
        result.data = Some(json!({ "recovery": "read the tree again" }));
        let tool_result = result.to_tool_result("call-2");
        assert_eq!(tool_result.is_error, Some(true));
        assert!(tool_result.content.starts_with("Error: refused\n[data] "));
        assert!(tool_result.content.contains("read the tree again"));
    }

    /// An empty payload is noise on every tool message that carries one.
    #[test]
    fn an_empty_data_object_adds_nothing() {
        let result = ToolExecutionResult::success("ok").with_data(json!({}));
        assert_eq!(result.to_tool_result("c").content, "ok");
    }

    /// A base64 screenshot is hundreds of kilobytes and is already rendered
    /// as an attachment line in the output. The model is told it exists.
    #[test]
    fn an_inline_screenshot_is_elided_not_inlined() {
        let big = "A".repeat(200_000);
        let result = ToolExecutionResult::success("clicked").with_data(json!({
            "rung": "pixel",
            "screenshot_base64": big,
            "screenshot_width": 800,
        }));
        let content = result.to_tool_result("c").content;
        assert!(!content.contains("AAAA"), "base64 leaked into the tool message");
        assert!(content.contains("screenshot_base64: 200000 chars omitted"), "{content}");
        assert!(content.contains("\"rung\":\"pixel\""));
        assert!(content.contains("\"screenshot_width\":800"));
    }

    /// A UI tree can be the largest thing a tool returns; it is summarised.
    #[test]
    fn a_bulky_element_tree_is_elided() {
        let elements: Vec<Value> = (0..500)
            .map(|i| json!({ "role": "button", "i": i }))
            .collect();
        let result = ToolExecutionResult::success("read")
            .with_data(json!({ "app": "Finder", "elements": elements }));
        let content = result.to_tool_result("c").content;
        assert!(content.contains("elements: 500 items omitted"), "{content}");
        assert!(content.contains("\"app\":\"Finder\""));
    }

    /// Secret-shaped keys are masked before the text reaches the model, the
    /// same way config-shaped JSON is masked elsewhere.
    #[test]
    fn secret_shaped_values_are_masked() {
        let result = ToolExecutionResult::success("done").with_data(json!({
            "api_key": "sk-1234567890abcdef",
        }));
        let content = result.to_tool_result("c").content;
        assert!(!content.contains("1234567890abcdef"), "{content}");
        assert!(content.contains('•'), "{content}");
    }

    /// The fold has a byte budget: a small payload rides along in full, a
    /// huge one is truncated rather than swallowing the context window.
    #[test]
    fn the_fold_is_bounded() {
        let wide = (0..200)
            .map(|i| format!("\"key_{i}\": \"{}\"", "x".repeat(100)))
            .collect::<Vec<_>>()
            .join(",");
        let data: Value = serde_json::from_str(&format!("{{{wide}}}")).unwrap();
        let result = ToolExecutionResult::success("ok").with_data(data);
        let content = result.to_tool_result("c").content;
        assert!(content.len() < TOOL_DATA_FOLD_LIMIT + 200, "{} bytes", content.len());
        assert!(content.contains("bytes omitted"), "the truncation says so");
    }

    /// A UI tree is elided as a payload, but the elements that carry a value
    /// or hold focus are exactly what the caller needs to tell "the typing
    /// landed" from "it went nowhere". Dropping the tree whole meant a date
    /// picker's `1.0 / 15.0 / 2024.0` never reached the model.
    #[test]
    fn an_elided_tree_still_reports_its_values() {
        let tree = json!([{
            "role": "window",
            "label": "Date Picker Task",
            "value": null,
            "focused": "known_true",
            "children": [
                { "role": "spin button", "label": "month", "value": "1.0", "focused": "known_true" },
                { "role": "spin button", "label": "day", "value": "15.0", "focused": "known_false" },
                { "role": "button", "label": "OK", "value": null, "focused": "known_false" },
            ]
        }]);
        let result = ToolExecutionResult::success("read").with_data(json!({ "ui_tree": tree }));
        let content = result.to_tool_result("c").content;
        assert!(content.contains("spin button \"month\" = \"1.0\""), "{content}");
        assert!(content.contains("spin button \"day\" = \"15.0\""), "{content}");
        assert!(content.contains("[focused]"), "{content}");
        // The button has neither, and the outline is a summary, not a copy.
        assert!(!content.contains("\"OK\""), "{content}");
    }

    /// The regression that started this: a result whose only bulky field is a
    /// tree still carries its small fields in full, so `effect` survives.
    #[test]
    fn the_small_fields_survive_a_bulky_tree() {
        let tree: Vec<Value> = (0..800)
            .map(|i| json!({ "role": "button", "label": format!("b{i}") }))
            .collect();
        let result = ToolExecutionResult::success("clicked").with_data(json!({
            "ui_tree": tree,
            "effect": "confirmed",
            "rung": "pixel",
        }));
        let content = result.to_tool_result("c").content;
        assert!(content.contains("\"effect\":\"confirmed\""), "{content}");
        assert!(content.contains("\"rung\":\"pixel\""), "{content}");
    }
}

#[cfg(test)]
mod trust_ceiling_tests {
    use super::*;

    #[test]
    fn lowering_is_one_way_until_reset() {
        let ceiling = SkillTrustCeiling::new(std::sync::Arc::new(
            std::sync::atomic::AtomicU8::new(SkillTrust::Trusted as u8),
        ));
        assert_eq!(ceiling.get(), SkillTrust::Trusted);

        ceiling.lower_to(SkillTrust::Community);
        assert_eq!(ceiling.get(), SkillTrust::Community);

        // A later trusted skill must not undo the constraint the turn earned.
        ceiling.lower_to(SkillTrust::Trusted);
        assert_eq!(ceiling.get(), SkillTrust::Community);

        ceiling.reset();
        assert_eq!(ceiling.get(), SkillTrust::Trusted);
    }

    /// Two contexts built from the same agent share one ceiling, so a tool
    /// lowering it is visible to the next context the agent builds.
    #[test]
    fn the_ceiling_is_shared_between_contexts() {
        let shared =
            std::sync::Arc::new(std::sync::atomic::AtomicU8::new(SkillTrust::Trusted as u8));
        let ctx = ToolContext::new("user", "conv")
            .with_skill_trust_ceiling(SkillTrustCeiling::new(shared.clone()));

        ctx.skill_trust_ceiling()
            .expect("ceiling attached")
            .lower_to(SkillTrust::Community);

        let next = ToolContext::new("user", "conv")
            .with_skill_trust_ceiling(SkillTrustCeiling::new(shared));
        assert_eq!(
            next.skill_trust_ceiling().expect("ceiling attached").get(),
            SkillTrust::Community
        );
    }

    /// A context built outside an agent turn has no ceiling to lower.
    #[test]
    fn a_bare_context_has_no_ceiling() {
        assert!(ToolContext::new("user", "conv")
            .skill_trust_ceiling()
            .is_none());
    }
}
