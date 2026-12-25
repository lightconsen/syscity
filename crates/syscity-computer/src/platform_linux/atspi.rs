//! Semantic AT-SPI layer on top of the persistent worker client.
//!
//! The worker owns native AT-SPI objects and exposes bounded raw summaries by
//! opaque token. This module turns those summaries into `UiElement` trees,
//! maps AT-SPI action names onto NOCA capabilities without inferring them from
//! roles, keeps at most eight immutable look bindings, and reports mutation
//! outcomes with explicit stage/readback semantics.
//!
//! Nothing in this module drives XTest, coordinates or synthetic keys: a
//! semantic action is either delivered by AT-SPI or refused.

use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use super::atspi_worker::{
    evaluate_readiness, native_atspi_enabled, AtspiEnvironment, AtspiReadiness, WorkerClient,
    WorkerError, WorkerOp, WorkerResponse, WorkerTransport, BACKEND_ATSPI_NATIVE,
};
use crate::types::{
    ActionEffect, ActionEvidence, AxAction, DeliveryDisposition, Rect, RetryDisposition, Rung,
    ScrollDirection, Tri, UiElement,
};

/// Maximum immutable looks kept at once.
pub const MAX_LOOKS: usize = 8;
/// Bound on cached node metadata entries (token -> summary).
pub const MAX_META_ENTRIES: usize = 4096;

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

// ── Wire payloads from the worker ─────────────────────────────────────────

/// One native action a node publishes, with its immutable native index.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawAction {
    pub index: u32,
    #[serde(default)]
    pub name: String,
}

/// Bounded node states returned by the worker.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeStates {
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub focused: Option<bool>,
    #[serde(default)]
    pub focusable: Option<bool>,
    #[serde(default)]
    pub editable: Option<bool>,
    #[serde(default)]
    pub read_only: Option<bool>,
    #[serde(default)]
    pub checked: Option<bool>,
    #[serde(default)]
    pub selected: Option<bool>,
    #[serde(default)]
    pub expanded: Option<bool>,
    #[serde(default)]
    pub expandable: Option<bool>,
    #[serde(default)]
    pub visible: Option<bool>,
    #[serde(default)]
    pub showing: Option<bool>,
}

/// Which native interfaces a node exposes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeInterfaces {
    #[serde(default)]
    pub action: bool,
    #[serde(default)]
    pub component: bool,
    #[serde(default)]
    pub editable_text: bool,
    #[serde(default)]
    pub text: bool,
    #[serde(default)]
    pub value: bool,
    #[serde(default)]
    pub selection: bool,
}

/// Normalized summary of one node, as sent by the worker.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RawNode {
    pub token: String,
    pub role: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub protected: bool,
    #[serde(default)]
    pub states: NodeStates,
    #[serde(default)]
    pub interfaces: NodeInterfaces,
    #[serde(default)]
    pub actions: Vec<RawAction>,
    #[serde(default)]
    pub child_count: Option<u32>,
    #[serde(default)]
    pub bounds: Option<Rect>,
}

impl RawNode {
    pub fn new(token: impl Into<String>, role: impl Into<String>) -> Self {
        Self {
            token: token.into(),
            role: role.into(),
            name: String::new(),
            protected: false,
            states: NodeStates::default(),
            interfaces: NodeInterfaces::default(),
            actions: Vec::new(),
            child_count: None,
            bounds: None,
        }
    }

    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.name = name.into();
        self
    }

    pub fn with_children(mut self, count: u32) -> Self {
        self.child_count = Some(count);
        self
    }

    pub fn protected(mut self) -> Self {
        self.protected = true;
        self
    }
}

#[derive(Debug, Clone, Deserialize)]
struct RootPayload {
    token: String,
    #[serde(default, alias = "app_name")]
    name: Option<String>,
    #[serde(default)]
    app_pid: Option<i32>,
    #[serde(default)]
    accessible_id: Option<String>,
    #[serde(default)]
    process_generation: Option<u64>,
}

#[derive(Debug, Clone, Deserialize)]
struct GetChildrenPayload {
    total: u32,
    #[serde(default)]
    children: Vec<RawNode>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
struct MutationAck {
    #[serde(default)]
    started: bool,
    #[serde(default)]
    returned: bool,
    #[serde(default)]
    accepted: bool,
}

/// Result of a text read-back.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReadTextPayload {
    pub text: String,
    #[serde(default)]
    pub truncated: bool,
}

/// Result of a numeric value read-back.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReadValuePayload {
    pub value: f64,
    #[serde(default)]
    pub read_only: bool,
}

// ── Capability mapping ────────────────────────────────────────────────────

/// NOCA semantic action vocabulary mapped from AT-SPI action names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SemanticAction {
    Press,
    Invoke,
    Select,
    Expand,
    Collapse,
    Increment,
    Decrement,
    ShowMenu,
    ScrollUp,
    ScrollDown,
    ScrollLeft,
    ScrollRight,
}

impl SemanticAction {
    /// Stable name advertised on `UiElement::actions`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Press => "press",
            Self::Invoke => "invoke",
            Self::Select => "select",
            Self::Expand => "expand",
            Self::Collapse => "collapse",
            Self::Increment => "increment",
            Self::Decrement => "decrement",
            Self::ShowMenu => "show_menu",
            Self::ScrollUp => "scroll_up",
            Self::ScrollDown => "scroll_down",
            Self::ScrollLeft => "scroll_left",
            Self::ScrollRight => "scroll_right",
        }
    }
}

fn normalize_action_name(name: &str) -> String {
    name.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// Classify one AT-SPI action name. Unknown or ambiguous shapes are not
/// inferred from roles; they return `None` and are not advertised.
pub fn classify_action_name(name: &str) -> Option<SemanticAction> {
    match normalize_action_name(name).as_str() {
        "click" | "press" | "toggle" | "check" => Some(SemanticAction::Press),
        "activate" | "invoke" => Some(SemanticAction::Invoke),
        "select" => Some(SemanticAction::Select),
        "expand" => Some(SemanticAction::Expand),
        "collapse" => Some(SemanticAction::Collapse),
        "increment" => Some(SemanticAction::Increment),
        "decrement" => Some(SemanticAction::Decrement),
        "showmenu" | "showcontextmenu" | "popupmenu" => Some(SemanticAction::ShowMenu),
        "scrollup" => Some(SemanticAction::ScrollUp),
        "scrolldown" => Some(SemanticAction::ScrollDown),
        "scrollleft" => Some(SemanticAction::ScrollLeft),
        "scrollright" => Some(SemanticAction::ScrollRight),
        _ => None,
    }
}

fn semantic_look(
    actions: &[RawAction],
    semantic: SemanticAction,
    token: &str,
) -> Result<LookAction, AtspiError> {
    let map = map_actions(actions);
    if let Some(mapped) = map.get(semantic) {
        return Ok(LookAction::Semantic { semantic: mapped.semantic });
    }
    if map.omitted_ambiguous > 0 {
        return Err(AtspiError::AmbiguousAction(format!(
            "element {token:?} publishes ambiguous actions for {}",
            semantic.as_str()
        )));
    }
    Err(AtspiError::UnsupportedAction(format!(
        "element {token:?} publishes no {} action",
        semantic.as_str()
    )))
}

/// A mapped action with its immutable native action binding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MappedAction {
    pub semantic: SemanticAction,
    pub index: u32,
    pub name: String,
}

/// Outcome of mapping a node's published actions.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionMap {
    pub mapped: Vec<MappedAction>,
    pub omitted_unknown: usize,
    pub omitted_ambiguous: usize,
}

impl ActionMap {
    pub fn get(&self, semantic: SemanticAction) -> Option<&MappedAction> {
        self.mapped.iter().find(|m| m.semantic == semantic)
    }
}

/// Map raw published actions. A semantic that appears more than once is
/// ambiguous and omitted entirely; unknown names are omitted and counted.
pub fn map_actions(actions: &[RawAction]) -> ActionMap {
    let mut counts: HashMap<SemanticAction, usize> = HashMap::new();
    let mut omitted_unknown = 0usize;
    for action in actions {
        match classify_action_name(&action.name) {
            Some(semantic) => *counts.entry(semantic).or_insert(0) += 1,
            None => omitted_unknown += 1,
        }
    }
    let mut mapped = Vec::new();
    for action in actions {
        let Some(semantic) = classify_action_name(&action.name) else {
            continue;
        };
        if counts.get(&semantic).copied().unwrap_or(0) > 1 {
            continue;
        }
        mapped.push(MappedAction {
            semantic,
            index: action.index,
            name: action.name.clone(),
        });
    }
    let omitted_ambiguous: usize = counts.values().copied().filter(|count| *count > 1).sum();
    ActionMap {
        mapped,
        omitted_unknown,
        omitted_ambiguous,
    }
}

fn is_protected_role(role: &str) -> bool {
    matches!(normalize_action_name(role).as_str(), "passwordtext" | "password")
}

fn is_protected_node(node: &RawNode) -> bool {
    node.protected || is_protected_role(&node.role)
}

fn truncate_chars(value: &str, max: usize) -> (String, bool) {
    let count = value.chars().count();
    if count <= max {
        (value.to_string(), false)
    } else {
        (value.chars().take(max).collect(), true)
    }
}

/// The action names a node advertises after capability mapping. Protected
/// controls advertise nothing, even if the provider published actions.
pub fn advertised_actions(node: &RawNode) -> Vec<String> {
    if is_protected_node(node) {
        return Vec::new();
    }
    let map = map_actions(&node.actions);
    let mut names: Vec<String> = map
        .mapped
        .iter()
        .map(|m| m.semantic.as_str().to_string())
        .collect();
    if node.interfaces.component && node.states.focusable == Some(true) {
        names.push("grab-focus".to_string());
    }
    if node.interfaces.editable_text
        && node.states.editable == Some(true)
        && node.states.read_only != Some(true)
    {
        names.push("set_text".to_string());
    }
    if node.interfaces.value && node.states.read_only != Some(true) {
        names.push("set-value".to_string());
    }
    if node.interfaces.selection {
        names.push("add_to_selection".to_string());
        names.push("remove_from_selection".to_string());
    }
    names
}

// ── Looks and mutation evidence ───────────────────────────────────────────

/// What a look will perform, resolved from a capability (never a role guess).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LookAction {
    Semantic { semantic: SemanticAction },
    Focus,
    SetText { value: String },
    SetValue { value: f64 },
    SetSelected { selected: bool },
}

impl LookAction {
    pub fn describe(&self) -> String {
        match self {
            Self::Semantic { semantic } => semantic.as_str().to_string(),
            Self::Focus => "grab-focus".to_string(),
            Self::SetText { .. } => "set_text".to_string(),
            Self::SetValue { .. } => "set-value".to_string(),
            Self::SetSelected { selected: true } => "add_to_selection".to_string(),
            Self::SetSelected { selected: false } => "remove_from_selection".to_string(),
        }
    }
}

/// Immutable native action binding captured when the look was created.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeActionBinding {
    pub index: u32,
    pub name: String,
}

/// An immutable, generation/worker-slot bound semantic look.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Look {
    pub id: u64,
    pub generation: u64,
    pub worker_slot: u64,
    pub element_token: String,
    pub action: LookAction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_action: Option<NativeActionBinding>,
    pub before_states: NodeStates,
    pub created_ms: u64,
}

/// A read-back result. `Unreadable` is a failed read, not "no value".
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReadbackValue {
    Text { text: String, truncated: bool },
    Value { value: f64, read_only: bool },
    Node { states: NodeStates },
    Unreadable { reason: String },
}

impl ReadbackValue {
    pub fn unreadable(reason: impl Into<String>) -> Self {
        Self::Unreadable { reason: reason.into() }
    }

    pub fn readable(&self) -> bool {
        !matches!(self, Self::Unreadable { .. })
    }
}

/// Result of one semantic mutation, with stage, delivery, retry safety and
/// read-back kept distinct.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MutationReport {
    pub success: bool,
    pub effect: ActionEffect,
    pub delivery: DeliveryDisposition,
    pub retry: RetryDisposition,
    pub verified: bool,
    pub accepted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub readback: Option<ReadbackValue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub readback_error: Option<String>,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub look_id: Option<u64>,
    pub backend: String,
    pub generation: u64,
}

impl MutationReport {
    fn new(
        generation: u64,
        look_id: Option<u64>,
        success: bool,
        effect: ActionEffect,
        delivery: DeliveryDisposition,
        message: impl Into<String>,
    ) -> Self {
        Self {
            success,
            effect,
            delivery,
            retry: delivery.retry(),
            verified: matches!(effect, ActionEffect::Confirmed),
            accepted: false,
            readback: None,
            readback_error: None,
            message: message.into(),
            recovery: None,
            look_id,
            backend: BACKEND_ATSPI_NATIVE.to_string(),
            generation,
        }
    }

    fn refused(
        generation: u64,
        look_id: Option<u64>,
        message: impl Into<String>,
        recovery: impl Into<String>,
    ) -> Self {
        let mut report = Self::new(
            generation,
            look_id,
            false,
            ActionEffect::Refused,
            DeliveryDisposition::NotDelivered,
            message,
        );
        report.recovery = Some(recovery.into());
        report
    }

    fn uncertain(generation: u64, look_id: Option<u64>, message: impl Into<String>) -> Self {
        let mut report = Self::new(
            generation,
            look_id,
            false,
            ActionEffect::Unverifiable,
            DeliveryDisposition::DeliveryUncertain,
            message,
        );
        report.recovery = Some(
            "the mutation may have started; re-observe the application before retrying or \
             escalating"
                .to_string(),
        );
        report
    }

    pub fn evidence(&self) -> ActionEvidence {
        let mut evidence = ActionEvidence::new(Rung::AxAction, self.effect)
            .with_delivery(self.delivery)
            .with_retry(self.retry);
        if let Some(recovery) = &self.recovery {
            evidence = evidence.with_recovery(recovery.clone());
        }
        evidence
    }
}

// ── Traversal limits and tree result ──────────────────────────────────────

/// Bounds applied to one tree read. Every walk is bounded and says so when a
/// bound cut it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TreeLimits {
    pub max_nodes: usize,
    pub max_depth: usize,
    pub max_children_per_batch: u32,
    pub max_name_chars: usize,
    pub max_text_chars: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_timeout: Option<Duration>,
}

impl Default for TreeLimits {
    fn default() -> Self {
        Self {
            max_nodes: 512,
            max_depth: 16,
            max_children_per_batch: 64,
            max_name_chars: 512,
            max_text_chars: 4096,
            request_timeout: None,
        }
    }
}

impl TreeLimits {
    pub fn validate(&self) -> Result<(), String> {
        if self.max_nodes == 0 {
            return Err("max_nodes must be at least 1".to_string());
        }
        if self.max_children_per_batch == 0 {
            return Err("max_children_per_batch must be at least 1".to_string());
        }
        Ok(())
    }
}

/// A bounded semantic tree read plus diagnostics.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SemanticTree {
    pub roots: Vec<UiElement>,
    pub backend: String,
    pub generation: u64,
    pub worker_slot: u64,
    pub root_token: String,
    pub nodes_read: usize,
    pub protected_count: usize,
    pub truncated: bool,
    pub frontier_remaining: usize,
    pub field_limit_hit: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub omitted_unknown_actions: Vec<String>,
}

impl SemanticTree {
    /// Complete means no node, branch or field was cut by a bound. A protected
    /// subtree skipped for privacy also makes the tree incomplete when it had
    /// children: the walker did not see them.
    pub fn is_complete(&self) -> bool {
        !self.truncated && !self.field_limit_hit && self.frontier_remaining == 0
    }

    pub fn elements(&self) -> &[UiElement] {
        &self.roots
    }
}

/// Diagnostics for the semantic provider.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AtspiDiagnostics {
    pub backend: String,
    pub ready: bool,
    pub generation: u64,
    pub worker_slot: u64,
    pub protected_count: usize,
    pub truncated: bool,
    pub frontier_remaining: usize,
    pub field_limit_hit: bool,
    pub looks: usize,
    pub max_looks: usize,
    pub registry_children: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nodes_read: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// What a cleanup pass released.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LookCleanupReport {
    pub released_looks: usize,
    pub released_tokens: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<String>,
}

// ── Errors ────────────────────────────────────────────────────────────────

/// Why a semantic request could not be performed. Provider readiness and
/// worker errors are distinct so callers can fail closed correctly.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum AtspiError {
    #[error("AT-SPI provider unavailable: {0}")]
    Unavailable(String),
    #[error("AT-SPI provider not ready: {0}")]
    NotReady(String),
    #[error("AT-SPI worker error: {0}")]
    Worker(WorkerError),
    #[error("AT-SPI protocol error: {0}")]
    Protocol(String),
    #[error("protected control refused: {0}")]
    Protected(String),
    #[error("stale look: {0}")]
    StaleLook(String),
    #[error("unknown element {0}")]
    UnknownElement(String),
    #[error("unsupported action: {0}")]
    UnsupportedAction(String),
    #[error("ambiguous action: {0}")]
    AmbiguousAction(String),
    #[error("invalid root selector: {0}")]
    InvalidSelector(String),
    #[error("root identity mismatch: {0}")]
    RootMismatch(String),
    #[error("invalid tree limits: {0}")]
    InvalidLimits(String),
}

impl From<WorkerError> for AtspiError {
    fn from(error: WorkerError) -> Self {
        Self::Worker(error)
    }
}

// ── Element id encoding ───────────────────────────────────────────────────

/// Encode an element id bound to the generation, worker slot and token.
pub fn element_id(generation: u64, worker_slot: u64, token: &str) -> String {
    format!("atspi:{generation}:{worker_slot}:{token}")
}

/// Parse an element id minted by [`element_id`].
pub fn parse_element_id(id: &str) -> Option<(u64, u64, String)> {
    let mut parts = id.splitn(4, ':');
    if parts.next()? != "atspi" {
        return None;
    }
    let generation = parts.next()?.parse::<u64>().ok()?;
    let worker_slot = parts.next()?.parse::<u64>().ok()?;
    let token = parts.next()?;
    if token.is_empty() {
        return None;
    }
    Some((generation, worker_slot, token.to_string()))
}

// ── Internal traversal state ──────────────────────────────────────────────

#[derive(Debug, Clone)]
struct NodeMeta {
    generation: u64,
    worker_slot: u64,
    node: RawNode,
}

#[derive(Debug, Clone, Default)]
struct TreeStats {
    protected_count: usize,
    truncated: bool,
    frontier_remaining: usize,
    field_limit_hit: bool,
    nodes_read: usize,
}

struct BuildCtx {
    limits: TreeLimits,
    generation: u64,
    worker_slot: u64,
    nodes_read: usize,
    protected_count: usize,
    truncated: bool,
    frontier_remaining: usize,
    field_limit_hit: bool,
    meta: HashMap<String, NodeMeta>,
    omitted_unknown_actions: Vec<String>,
}

struct UnavailableTransport {
    reason: String,
}

impl WorkerTransport for UnavailableTransport {
    fn exchange(
        &mut self,
        _request: &super::atspi_worker::WorkerRequest,
        _deadline: Duration,
    ) -> Result<WorkerResponse, WorkerError> {
        Err(WorkerError::Unavailable(self.reason.clone()))
    }
}

// ── Service ───────────────────────────────────────────────────────────────

/// Managed semantic AT-SPI service over one persistent worker transport.
pub struct AtspiService {
    client: WorkerClient<Box<dyn WorkerTransport>>,
    looks: HashMap<u64, Look>,
    next_look_id: u64,
    meta: HashMap<String, NodeMeta>,
    meta_order: VecDeque<String>,
    last_tree: Option<TreeStats>,
}

impl AtspiService {
    /// Construct from an explicit transport (used by tests and by Linux
    /// startup once the process worker has been spawned).
    pub fn with_transport(transport: Box<dyn WorkerTransport>, env: AtspiEnvironment) -> Self {
        Self {
            client: WorkerClient::new(transport, env),
            looks: HashMap::new(),
            next_look_id: 1,
            meta: HashMap::new(),
            meta_order: VecDeque::new(),
            last_tree: None,
        }
    }

    /// Build a service around the persistent Python worker on Linux, or an
    /// honest unavailable provider elsewhere / when disabled by environment.
    pub fn connect() -> Self {
        let env = AtspiEnvironment::from_env();
        #[cfg(target_os = "linux")]
        let transport: Box<dyn WorkerTransport> = if !native_atspi_enabled() {
            Box::new(UnavailableTransport {
                reason: "SYSCITY_LINUX_NATIVE_ATSPI=0 disables the native AT-SPI worker"
                    .to_string(),
            })
        } else if let Some(problem) = env.problems().into_iter().next() {
            Box::new(UnavailableTransport { reason: problem })
        } else {
            match super::atspi_worker::ProcessWorkerTransport::spawn() {
                Ok(transport) => Box::new(transport),
                Err(error) => Box::new(UnavailableTransport { reason: error.to_string() }),
            }
        };
        #[cfg(not(target_os = "linux"))]
        let transport: Box<dyn WorkerTransport> = {
            let _ = &env;
            let _ = native_atspi_enabled;
            Box::new(UnavailableTransport {
                reason: "native AT-SPI worker requires Linux".to_string(),
            })
        };
        Self::with_transport(transport, env)
    }

    /// Set the default per-request timeout.
    pub fn set_timeout(&mut self, timeout: Duration) {
        self.client.set_timeout(timeout);
    }

    /// Handshake the worker. Failure leaves the service unready with reasons.
    pub fn start(&mut self) -> AtspiReadiness {
        self.clear_provider_state();
        match self.client.handshake() {
            Ok(readiness) => readiness,
            Err(error) => self.unready_readiness(error.to_string()),
        }
    }

    /// Replace the worker transport and handshake; old looks and metadata are
    /// invalidated by the new generation.
    pub fn restart(&mut self, transport: Box<dyn WorkerTransport>) -> AtspiReadiness {
        self.clear_provider_state();
        match self.client.restart(transport) {
            Ok(readiness) => readiness,
            Err(error) => self.unready_readiness(error.to_string()),
        }
    }

    fn unready_readiness(&self, reason: String) -> AtspiReadiness {
        AtspiReadiness {
            ready: false,
            backend: BACKEND_ATSPI_NATIVE.to_string(),
            generation: self.client.generation(),
            worker_slot: self.client.worker_slot(),
            registry_children: self.client.hello().map(|h| h.registry_children),
            reasons: vec![reason],
        }
    }

    /// Current readiness snapshot without mutating state.
    pub fn readiness(&self) -> AtspiReadiness {
        if let Some(error) = self.client.last_error() {
            if !self.client.is_ready() {
                return self.unready_readiness(error.to_string());
            }
        }
        let mut readiness = evaluate_readiness(self.client.env(), self.client.hello());
        if self.client.is_ready() {
            readiness.generation = self.client.generation();
            readiness.worker_slot = self.client.worker_slot();
        }
        readiness
    }

    pub fn is_ready(&self) -> bool {
        self.client.is_ready()
    }

    pub fn generation(&self) -> u64 {
        self.client.generation()
    }

    pub fn worker_slot(&self) -> u64 {
        self.client.worker_slot()
    }

    pub fn diagnostics(&self) -> AtspiDiagnostics {
        AtspiDiagnostics {
            backend: BACKEND_ATSPI_NATIVE.to_string(),
            ready: self.client.is_ready(),
            generation: self.client.generation(),
            worker_slot: self.client.worker_slot(),
            protected_count: self
                .last_tree
                .as_ref()
                .map(|t| t.protected_count)
                .unwrap_or(0),
            truncated: self
                .last_tree
                .as_ref()
                .map(|t| t.truncated)
                .unwrap_or(false),
            frontier_remaining: self
                .last_tree
                .as_ref()
                .map(|t| t.frontier_remaining)
                .unwrap_or(0),
            field_limit_hit: self
                .last_tree
                .as_ref()
                .map(|t| t.field_limit_hit)
                .unwrap_or(false),
            looks: self.looks.len(),
            max_looks: MAX_LOOKS,
            registry_children: self.client.hello().map(|h| h.registry_children),
            nodes_read: self.last_tree.as_ref().map(|t| t.nodes_read),
            error: self.client.last_error().map(str::to_string),
        }
    }

    /// Note that the session bus address changed: bump generation, drop the
    /// worker binding and clear every look/metadata entry.
    pub fn note_bus_change(&mut self, new_address: impl Into<String>) -> AtspiReadiness {
        self.clear_provider_state();
        let generation = self.client.note_bus_changed(new_address);
        AtspiReadiness {
            ready: false,
            backend: BACKEND_ATSPI_NATIVE.to_string(),
            generation,
            worker_slot: self.client.worker_slot(),
            registry_children: None,
            reasons: vec!["AT-SPI session bus changed".to_string()],
        }
    }

    /// Drop the worker; old looks are cleared locally so cleanup stays
    /// possible even when the worker is gone.
    pub fn disconnect(&mut self, reason: impl Into<String>) {
        let reason = reason.into();
        self.clear_provider_state();
        self.client.disconnect(reason);
    }

    /// Check the worker session; a changed bus invalidates the generation and
    /// clears looks/metadata.
    pub fn verify_session(&mut self) -> bool {
        if !self.client.verify_session() {
            self.clear_provider_state();
            return false;
        }
        true
    }

    fn clear_provider_state(&mut self) {
        self.looks.clear();
        self.meta.clear();
        self.meta_order.clear();
        self.last_tree = None;
    }

    fn ensure_ready(&mut self) -> Result<(u64, u64), AtspiError> {
        if !self.verify_session() {
            return Err(AtspiError::NotReady(
                "AT-SPI session changed; re-handshake the worker".to_string(),
            ));
        }
        if !self.client.is_ready() {
            let reason = self
                .client
                .last_error()
                .unwrap_or("AT-SPI worker handshake has not completed")
                .to_string();
            return Err(AtspiError::NotReady(reason));
        }
        let generation = self.client.generation();
        let slot = self.client.worker_slot();
        if generation == 0 || slot == 0 {
            return Err(AtspiError::NotReady("AT-SPI worker generation is unbound".to_string()));
        }
        Ok((generation, slot))
    }

    fn call_worker(
        &mut self,
        op: WorkerOp,
        timeout: Option<Duration>,
    ) -> Result<WorkerResponse, AtspiError> {
        let generation = self.client.generation();
        let slot = self.client.worker_slot();
        let result = self.client.call(op, timeout);
        if self.client.generation() != generation
            || self.client.worker_slot() != slot
            || !self.client.is_ready()
        {
            self.clear_provider_state();
        }
        result.map_err(AtspiError::Worker)
    }

    fn remember_meta(&mut self, token: String, meta: NodeMeta) {
        if self.meta.insert(token.clone(), meta).is_none() {
            self.meta_order.push_back(token);
        }
        while self.meta_order.len() > MAX_META_ENTRIES {
            if let Some(old) = self.meta_order.pop_front() {
                self.meta.remove(&old);
            }
        }
    }

    // ── Tree read ─────────────────────────────────────────────────────────

    /// Read the bounded semantic tree for an exact root selector.
    pub fn read_tree(
        &mut self,
        selector: &RootSelector,
        limits: &TreeLimits,
    ) -> Result<SemanticTree, AtspiError> {
        selector.validate().map_err(AtspiError::InvalidSelector)?;
        limits.validate().map_err(AtspiError::InvalidLimits)?;
        let (generation, worker_slot) = self.ensure_ready()?;
        let timeout = limits.request_timeout;

        let payload = self.resolve_root(selector, timeout)?;
        let root_response =
            self.call_worker(WorkerOp::GetNode { token: payload.token.clone() }, timeout)?;
        let root_raw: RawNode = decode_payload(&root_response)?;
        if root_raw.token != payload.token {
            return Err(AtspiError::RootMismatch(format!(
                "node response token {:?} does not name resolved root {:?}",
                root_raw.token, payload.token
            )));
        }

        let mut ctx = BuildCtx {
            limits: limits.clone(),
            generation,
            worker_slot,
            nodes_read: 0,
            protected_count: 0,
            truncated: false,
            frontier_remaining: 0,
            field_limit_hit: false,
            meta: HashMap::new(),
            omitted_unknown_actions: Vec::new(),
        };
        let root_element = self.build_element(root_raw, 0, timeout, &mut ctx)?;

        if self.client.generation() != generation || self.client.worker_slot() != worker_slot {
            return Err(AtspiError::StaleLook(
                "AT-SPI generation changed during tree read".to_string(),
            ));
        }

        for (token, meta) in ctx.meta {
            self.remember_meta(token, meta);
        }
        let stats = TreeStats {
            protected_count: ctx.protected_count,
            truncated: ctx.truncated,
            frontier_remaining: ctx.frontier_remaining,
            field_limit_hit: ctx.field_limit_hit,
            nodes_read: ctx.nodes_read,
        };
        self.last_tree = Some(stats.clone());

        Ok(SemanticTree {
            roots: vec![root_element],
            backend: BACKEND_ATSPI_NATIVE.to_string(),
            generation,
            worker_slot,
            root_token: payload.token,
            nodes_read: stats.nodes_read,
            protected_count: stats.protected_count,
            truncated: stats.truncated,
            frontier_remaining: stats.frontier_remaining,
            field_limit_hit: stats.field_limit_hit,
            omitted_unknown_actions: ctx.omitted_unknown_actions,
        })
    }

    fn resolve_root(
        &mut self,
        selector: &RootSelector,
        timeout: Option<Duration>,
    ) -> Result<RootPayload, AtspiError> {
        let response =
            self.call_worker(WorkerOp::ResolveApp { selector: selector.clone() }, timeout)?;
        let payload: RootPayload = decode_payload(&response)?;
        if payload.token.trim().is_empty() {
            return Err(AtspiError::RootMismatch(
                "worker returned an empty root token".to_string(),
            ));
        }
        if let Some(token) = &selector.window_token {
            if &payload.token != token {
                return Err(AtspiError::RootMismatch(format!(
                    "requested window token {token:?}, worker resolved {:?}",
                    payload.token
                )));
            }
        }
        if let Some(pid) = selector.app_pid {
            match payload.app_pid {
                Some(actual) if actual == pid => {}
                Some(actual) => {
                    return Err(AtspiError::RootMismatch(format!(
                        "requested app pid {pid}, worker resolved pid {actual}"
                    )));
                }
                None => {
                    return Err(AtspiError::RootMismatch(format!(
                        "requested app pid {pid}, worker did not identify the root pid"
                    )));
                }
            }
        }
        if let Some(accessible_id) = &selector.accessible_id {
            match payload.accessible_id.as_deref() {
                Some(actual) if actual == accessible_id => {}
                Some(actual) => {
                    return Err(AtspiError::RootMismatch(format!(
                        "requested accessible id {accessible_id:?}, worker resolved {actual:?}"
                    )));
                }
                None => {
                    return Err(AtspiError::RootMismatch(format!(
                        "requested accessible id {accessible_id:?}, worker did not publish one"
                    )));
                }
            }
        }
        if let Some(name) = &selector.app_name {
            match payload.name.as_deref() {
                Some(actual) if actual == name => {}
                Some(actual) => {
                    return Err(AtspiError::RootMismatch(format!(
                        "requested application {name:?}, worker resolved {actual:?}"
                    )));
                }
                None => {
                    return Err(AtspiError::RootMismatch(format!(
                        "requested application {name:?}, worker did not identify a name"
                    )));
                }
            }
        }
        if let Some(wanted) = selector.process_generation {
            let actual = match payload.process_generation {
                Some(actual) => Some(actual),
                None => payload
                    .app_pid
                    .or(selector.app_pid)
                    .and_then(proc_starttime),
            };
            match actual {
                Some(actual) if actual == wanted => {}
                Some(actual) => {
                    return Err(AtspiError::RootMismatch(format!(
                        "requested process generation {wanted}, root process is generation {actual}"
                    )));
                }
                None => {
                    return Err(AtspiError::RootMismatch(format!(
                        "requested process generation {wanted}, but the root process generation \
                         could not be established"
                    )));
                }
            }
        }
        Ok(payload)
    }

    fn build_element(
        &mut self,
        raw: RawNode,
        depth: usize,
        timeout: Option<Duration>,
        ctx: &mut BuildCtx,
    ) -> Result<UiElement, AtspiError> {
        if raw.token.trim().is_empty() {
            return Err(AtspiError::Protocol("worker returned a node without a token".to_string()));
        }
        if raw.role.trim().is_empty() {
            return Err(AtspiError::Protocol(format!("node {} has no role", raw.token)));
        }
        ctx.nodes_read += 1;
        let token = raw.token.clone();
        let protected = is_protected_node(&raw);
        let id = element_id(ctx.generation, ctx.worker_slot, &token);

        let (label, label_truncated) = if protected || raw.name.is_empty() {
            (None, false)
        } else {
            let (text, truncated) = truncate_chars(&raw.name, ctx.limits.max_name_chars);
            if truncated {
                ctx.field_limit_hit = true;
                ctx.truncated = true;
            }
            (Some(text), truncated)
        };

        let mut element = UiElement {
            id,
            role: raw.role.clone(),
            label,
            value: None,
            bounds: raw.bounds,
            enabled: Tri::from(raw.states.enabled),
            focused: Tri::from(raw.states.focused),
            actions: Some(if protected {
                Vec::new()
            } else {
                let actions = advertised_actions(&raw);
                for action in &raw.actions {
                    if classify_action_name(&action.name).is_none()
                        && !ctx.omitted_unknown_actions.contains(&action.name)
                    {
                        ctx.omitted_unknown_actions.push(action.name.clone());
                    }
                }
                actions
            }),
            children: Vec::new(),
            children_count: raw.child_count,
            truncated: label_truncated,
            protected,
        };

        ctx.meta.insert(
            token.clone(),
            NodeMeta {
                generation: ctx.generation,
                worker_slot: ctx.worker_slot,
                node: raw.clone(),
            },
        );

        if protected {
            ctx.protected_count += 1;
            let child_count = raw.child_count;
            if child_count.map(|c| c > 0).unwrap_or(true) {
                element.truncated = true;
                ctx.truncated = true;
                ctx.frontier_remaining += child_count.unwrap_or(1) as usize;
            }
            return Ok(element);
        }

        if depth >= ctx.limits.max_depth {
            if let Some(count) = raw.child_count {
                if count > 0 {
                    element.truncated = true;
                    ctx.truncated = true;
                    ctx.frontier_remaining += count as usize;
                }
            } else if !raw.actions.is_empty() || raw.interfaces.component || raw.interfaces.text {
                // A node we know can have content whose child count is absent:
                // depth prevented checking, so it is not complete.
                element.truncated = true;
                ctx.truncated = true;
                ctx.frontier_remaining += 1;
            }
            return Ok(element);
        }

        if raw.child_count == Some(0) {
            return Ok(element);
        }

        let mut total: Option<u32> = raw.child_count;
        let mut start: u32 = 0;
        let batch_cap = ctx.limits.max_children_per_batch.max(1);
        let max_nodes = ctx.limits.max_nodes;
        let mut children = Vec::new();

        loop {
            if let Some(total_count) = total {
                if start >= total_count {
                    break;
                }
            }
            let remaining_budget = max_nodes.saturating_sub(ctx.nodes_read);
            if remaining_budget == 0 {
                let remaining = match total {
                    Some(total_count) => total_count.saturating_sub(start),
                    None => 1,
                };
                element.truncated = true;
                ctx.truncated = true;
                ctx.frontier_remaining += remaining.max(1) as usize;
                break;
            }
            let want = match total {
                Some(total_count) => (total_count - start)
                    .min(batch_cap)
                    .min(remaining_budget as u32),
                None => batch_cap.min(remaining_budget as u32),
            };
            if want == 0 {
                break;
            }
            let response = self.call_worker(
                WorkerOp::GetChildren {
                    token: token.clone(),
                    start,
                    count: want,
                },
                timeout,
            )?;
            if self.client.generation() != ctx.generation
                || self.client.worker_slot() != ctx.worker_slot
            {
                return Err(AtspiError::StaleLook(
                    "AT-SPI generation changed during tree traversal".to_string(),
                ));
            }
            let payload: GetChildrenPayload = decode_payload(&response)?;
            total = Some(payload.total);
            if raw.child_count.is_none() {
                element.children_count = Some(payload.total);
            }
            if start >= payload.total {
                break;
            }
            let fetched = payload.children.len() as u32;
            if fetched > want {
                return Err(AtspiError::Protocol(format!(
                    "worker returned {fetched} children for a request of {want}"
                )));
            }
            for child in payload.children {
                let child_element = self.build_element(child, depth + 1, timeout, ctx)?;
                children.push(child_element);
            }
            if fetched < want {
                // The provider could not read some slots in the requested
                // range (defunct/missing). They exist in the count but not in
                // the tree, so the read is explicitly incomplete.
                let missing = (want - fetched) as usize;
                element.truncated = true;
                ctx.truncated = true;
                ctx.frontier_remaining += missing;
            }
            start = start.saturating_add(want);
            if let Some(total_count) = total {
                if start >= total_count {
                    break;
                }
            }
        }

        element.children = children;
        if element.truncated || label_truncated {
            ctx.truncated = true;
        }
        Ok(element)
    }

    // ── Looks ─────────────────────────────────────────────────────────────

    pub fn look(&self, id: u64) -> Option<&Look> {
        self.looks.get(&id)
    }

    pub fn look_count(&self) -> usize {
        self.looks.len()
    }

    fn meta_for(&self, token: &str) -> Result<&NodeMeta, AtspiError> {
        let meta = self
            .meta
            .get(token)
            .ok_or_else(|| AtspiError::UnknownElement(token.to_string()))?;
        if meta.generation != self.client.generation()
            || meta.worker_slot != self.client.worker_slot()
        {
            return Err(AtspiError::StaleLook(format!(
                "element metadata {token:?} belongs to an older generation"
            )));
        }
        Ok(meta)
    }

    /// Bind an immutable look to the exact element token and capability.
    pub fn create_look(&mut self, token: &str, action: LookAction) -> Result<Look, AtspiError> {
        let (generation, worker_slot) = match self.ensure_ready() {
            Ok(values) => values,
            Err(AtspiError::NotReady(reason)) => return Err(AtspiError::NotReady(reason)),
            Err(other) => return Err(other),
        };
        let meta = self.meta_for(token)?.clone();
        if is_protected_node(&meta.node) {
            return Err(AtspiError::Protected(format!("element {token:?} is protected")));
        }
        let native_action = match &action {
            LookAction::Semantic { semantic } => {
                let map = map_actions(&meta.node.actions);
                let mapped = map.get(*semantic).ok_or_else(|| {
                    if map.omitted_ambiguous > 0 {
                        AtspiError::AmbiguousAction(format!(
                            "element {token:?} publishes ambiguous actions for {}",
                            semantic.as_str()
                        ))
                    } else {
                        AtspiError::UnsupportedAction(format!(
                            "element {token:?} does not publish {}",
                            semantic.as_str()
                        ))
                    }
                })?;
                Some(NativeActionBinding {
                    index: mapped.index,
                    name: mapped.name.clone(),
                })
            }
            LookAction::Focus => {
                if !(meta.node.interfaces.component && meta.node.states.focusable == Some(true)) {
                    return Err(AtspiError::UnsupportedAction(format!(
                        "element {token:?} is not a focusable component"
                    )));
                }
                None
            }
            LookAction::SetText { .. } => {
                if !(meta.node.interfaces.editable_text
                    && meta.node.states.editable == Some(true)
                    && meta.node.states.read_only != Some(true))
                {
                    return Err(AtspiError::UnsupportedAction(format!(
                        "element {token:?} does not support editable text"
                    )));
                }
                None
            }
            LookAction::SetValue { .. } => {
                if !(meta.node.interfaces.value && meta.node.states.read_only != Some(true)) {
                    return Err(AtspiError::UnsupportedAction(format!(
                        "element {token:?} is not a writable value control"
                    )));
                }
                None
            }
            LookAction::SetSelected { .. } => {
                if !meta.node.interfaces.selection {
                    return Err(AtspiError::UnsupportedAction(format!(
                        "element {token:?} is not in a Selection container"
                    )));
                }
                None
            }
        };

        let id = self.next_look_id;
        self.next_look_id = self.next_look_id.saturating_add(1);
        let look = Look {
            id,
            generation,
            worker_slot,
            element_token: token.to_string(),
            action,
            native_action,
            before_states: meta.node.states.clone(),
            created_ms: now_ms(),
        };

        if self.looks.len() >= MAX_LOOKS {
            if let Some((&oldest_id, _)) = self.looks.iter().min_by_key(|(id, _)| **id) {
                let evicted = self.looks.remove(&oldest_id);
                if let Some(evicted) = evicted {
                    self.release_token_if_unused_best_effort(&evicted.element_token);
                }
            }
        }
        if self.looks.len() >= MAX_LOOKS {
            let oldest = self.looks.keys().copied().min();
            if let Some(oldest) = oldest {
                self.looks.remove(&oldest);
            }
        }
        self.looks.insert(id, look.clone());
        Ok(look)
    }

    /// Resolve an [`AxAction`] through node capabilities into a look.
    pub fn look_for_ax_action(
        &mut self,
        token: &str,
        action: &AxAction,
    ) -> Result<Look, AtspiError> {
        let meta = self.meta_for(token)?.clone();
        if is_protected_node(&meta.node) {
            return Err(AtspiError::Protected(format!("element {token:?} is protected")));
        }
        let look_action = match action {
            AxAction::Press => {
                let map = map_actions(&meta.node.actions);
                if let Some(mapped) = map.get(SemanticAction::Press) {
                    LookAction::Semantic { semantic: mapped.semantic }
                } else if let Some(mapped) = map.get(SemanticAction::Invoke) {
                    LookAction::Semantic { semantic: mapped.semantic }
                } else if map.omitted_ambiguous > 0 {
                    return Err(AtspiError::AmbiguousAction(format!(
                        "element {token:?} publishes ambiguous press actions"
                    )));
                } else {
                    return Err(AtspiError::UnsupportedAction(format!(
                        "element {token:?} publishes no press/invoke action"
                    )));
                }
            }
            AxAction::SetValue { value } => {
                if meta.node.interfaces.editable_text
                    && meta.node.states.editable == Some(true)
                    && meta.node.states.read_only != Some(true)
                {
                    LookAction::SetText { value: value.clone() }
                } else if meta.node.interfaces.value && meta.node.states.read_only != Some(true) {
                    let parsed = value.trim().parse::<f64>().ok().filter(|v| v.is_finite());
                    match parsed {
                        Some(number) => LookAction::SetValue { value: number },
                        None => {
                            return Err(AtspiError::UnsupportedAction(format!(
                                "value {value:?} is not numeric for Value interface on {token:?}"
                            )));
                        }
                    }
                } else {
                    return Err(AtspiError::UnsupportedAction(format!(
                        "element {token:?} has no writable text or value capability"
                    )));
                }
            }
            AxAction::Invoke => {
                let map = map_actions(&meta.node.actions);
                if let Some(mapped) = map
                    .get(SemanticAction::Invoke)
                    .or_else(|| map.get(SemanticAction::Press))
                {
                    LookAction::Semantic { semantic: mapped.semantic }
                } else {
                    return Err(AtspiError::UnsupportedAction(format!(
                        "element {token:?} publishes no invoke/press action"
                    )));
                }
            }
            AxAction::Toggle => {
                let map = map_actions(&meta.node.actions);
                if let Some(mapped) = map.get(SemanticAction::Press) {
                    LookAction::Semantic { semantic: mapped.semantic }
                } else {
                    return Err(AtspiError::UnsupportedAction(format!(
                        "element {token:?} publishes no toggle action"
                    )));
                }
            }
            AxAction::Select => {
                match semantic_look(&meta.node.actions, SemanticAction::Select, token) {
                    Ok(look) => look,
                    Err(AtspiError::UnsupportedAction(_)) if meta.node.interfaces.selection => {
                        LookAction::SetSelected { selected: true }
                    }
                    Err(error) => return Err(error),
                }
            }
            AxAction::Expand => semantic_look(&meta.node.actions, SemanticAction::Expand, token)?,
            AxAction::Collapse => {
                semantic_look(&meta.node.actions, SemanticAction::Collapse, token)?
            }
            AxAction::Increment => {
                semantic_look(&meta.node.actions, SemanticAction::Increment, token)?
            }
            AxAction::Decrement => {
                semantic_look(&meta.node.actions, SemanticAction::Decrement, token)?
            }
            AxAction::ShowMenu => {
                semantic_look(&meta.node.actions, SemanticAction::ShowMenu, token)?
            }
            AxAction::Scroll { direction } => {
                let semantic = match direction {
                    ScrollDirection::Up => SemanticAction::ScrollUp,
                    ScrollDirection::Down => SemanticAction::ScrollDown,
                    ScrollDirection::Left => SemanticAction::ScrollLeft,
                    ScrollDirection::Right => SemanticAction::ScrollRight,
                };
                semantic_look(&meta.node.actions, semantic, token)?
            }
            AxAction::AddToSelection | AxAction::RemoveFromSelection => {
                if !meta.node.interfaces.selection {
                    return Err(AtspiError::UnsupportedAction(format!(
                        "element {token:?} is not in a Selection container"
                    )));
                }
                LookAction::SetSelected {
                    selected: matches!(action, AxAction::AddToSelection),
                }
            }
            AxAction::Focus => {
                if meta.node.interfaces.component && meta.node.states.focusable == Some(true) {
                    LookAction::Focus
                } else {
                    return Err(AtspiError::UnsupportedAction(format!(
                        "element {token:?} is not focusable"
                    )));
                }
            }
        };
        self.create_look(token, look_action)
    }

    fn release_token_if_unused_best_effort(&mut self, token: &str) {
        if self.looks.values().any(|look| look.element_token == token) {
            return;
        }
        if !self.client.is_ready() {
            return;
        }
        if let Err(error) = self.call_worker(WorkerOp::Release { token: token.to_string() }, None) {
            tracing::warn!(token, error = %error, "AT-SPI token release failed");
        }
    }

    /// Release one look. The look is always removed locally; a provider error
    /// is reported in `errors` instead of leaving the look stuck.
    pub fn release_look(&mut self, look_id: u64) -> LookCleanupReport {
        let Some(look) = self.looks.remove(&look_id) else {
            return LookCleanupReport::default();
        };
        let mut report = LookCleanupReport {
            released_looks: 1,
            ..LookCleanupReport::default()
        };
        if self
            .looks
            .values()
            .any(|other| other.element_token == look.element_token)
        {
            return report;
        }
        if !self.client.is_ready() {
            return report;
        }
        match self.call_worker(
            WorkerOp::Release {
                token: look.element_token.clone(),
            },
            None,
        ) {
            Ok(_) => report.released_tokens = 1,
            Err(error) => report.errors.push(error.to_string()),
        }
        report
    }

    /// Release every look and each token no longer referenced. Works after a
    /// worker disconnect: local looks are cleared first, and any provider
    /// release errors are reported rather than losing the cleanup.
    pub fn release_all_looks(&mut self) -> LookCleanupReport {
        let look_count = self.looks.len();
        let mut tokens: Vec<String> = Vec::new();
        for look in self.looks.values() {
            if !tokens.contains(&look.element_token) {
                tokens.push(look.element_token.clone());
            }
        }
        self.looks.clear();
        let mut report = LookCleanupReport {
            released_looks: look_count,
            ..LookCleanupReport::default()
        };
        if !self.client.is_ready() {
            return report;
        }
        for token in tokens {
            match self.call_worker(WorkerOp::Release { token }, None) {
                Ok(_) => report.released_tokens += 1,
                Err(error) => {
                    report.errors.push(error.to_string());
                    if !self.client.is_ready() {
                        break;
                    }
                }
            }
        }
        report
    }

    /// Alias used by adapter cleanup paths.
    pub fn cleanup_looks(&mut self) -> LookCleanupReport {
        self.release_all_looks()
    }

    // ── Mutation ──────────────────────────────────────────────────────────

    /// Execute one previously bound look. The look is consumed even when the
    /// outcome is uncertain so it can never be replayed.
    pub fn perform_look(&mut self, look_id: u64) -> Result<MutationReport, AtspiError> {
        let Some(look) = self.looks.remove(&look_id) else {
            return Err(AtspiError::StaleLook(format!(
                "look {look_id} is unknown or already consumed"
            )));
        };
        let generation = self.client.generation();
        if !self.client.is_ready() || !self.client.verify_session() {
            if !self.client.is_ready() {
                self.clear_provider_state();
            }
            return Ok(MutationReport::refused(
                generation,
                Some(look_id),
                "AT-SPI worker is not ready",
                "re-handshake the AT-SPI worker and re-observe the application",
            ));
        }
        if look.generation != self.client.generation()
            || look.worker_slot != self.client.worker_slot()
        {
            return Ok(MutationReport::refused(
                generation,
                Some(look_id),
                "look belongs to an older provider generation",
                "re-observe the application and create a fresh look",
            ));
        }
        let current_generation = self.client.generation();
        if let Ok(meta) = self.meta_for(&look.element_token) {
            if is_protected_node(&meta.node) {
                return Ok(MutationReport::refused(
                    current_generation,
                    Some(look_id),
                    "protected control refuses semantic mutation",
                    "do not read or modify a protected control",
                ));
            }
        }

        let op = match &look.action {
            LookAction::Semantic { semantic } => {
                let Some(binding) = &look.native_action else {
                    return Ok(MutationReport::refused(
                        current_generation,
                        Some(look_id),
                        format!("look has no native action binding for {}", semantic.as_str()),
                        "re-observe the application and create a fresh look",
                    ));
                };
                WorkerOp::DoAction {
                    token: look.element_token.clone(),
                    index: binding.index,
                    name: binding.name.clone(),
                }
            }
            LookAction::Focus => WorkerOp::GrabFocus {
                token: look.element_token.clone(),
            },
            LookAction::SetText { value } => WorkerOp::SetText {
                token: look.element_token.clone(),
                text: value.clone(),
            },
            LookAction::SetValue { value } => WorkerOp::SetValue {
                token: look.element_token.clone(),
                value: *value,
            },
            LookAction::SetSelected { selected } => WorkerOp::SetSelected {
                token: look.element_token.clone(),
                selected: *selected,
            },
        };

        let result = self.call_worker(op, None);
        match result {
            Ok(response) => match decode_payload::<MutationAck>(&response) {
                Ok(ack) => Ok(self.finish_ack(&look, ack, current_generation)),
                Err(error) => Ok(MutationReport::uncertain(
                    current_generation,
                    Some(look_id),
                    format!("worker returned an unreadable mutation reply: {error}"),
                )),
            },
            Err(AtspiError::Worker(error)) => {
                Ok(self.failure_report(&look, &error, current_generation))
            }
            Err(other) => Ok(MutationReport::uncertain(
                current_generation,
                Some(look_id),
                format!("semantic mutation failed after dispatch: {other}"),
            )),
        }
    }

    fn failure_report(
        &mut self,
        look: &Look,
        error: &WorkerError,
        generation: u64,
    ) -> MutationReport {
        match error {
            WorkerError::NotReady(reason) => MutationReport::refused(
                self.client.generation().max(generation),
                Some(look.id),
                format!("AT-SPI worker is not ready: {reason}"),
                "re-handshake the AT-SPI worker and re-observe the application",
            ),
            WorkerError::RemoteAt {
                message, started: Some(false), ..
            } => MutationReport::refused(
                self.client.generation().max(generation),
                Some(look.id),
                format!("provider refused before starting: {message}"),
                "re-observe the application; the mutation never started",
            ),
            WorkerError::RemoteAt {
                message, started: Some(true), ..
            } => MutationReport::uncertain(
                self.client.generation().max(generation),
                Some(look.id),
                format!("mutation started then failed: {message}"),
            ),
            WorkerError::RemoteAt { message, started: None, .. } => MutationReport::uncertain(
                self.client.generation().max(generation),
                Some(look.id),
                format!("mutation failed with unknown stage: {message}"),
            ),
            WorkerError::Remote(message) => MutationReport::uncertain(
                self.client.generation().max(generation),
                Some(look.id),
                format!("mutation failed with unknown stage: {message}"),
            ),
            WorkerError::Timeout => MutationReport::uncertain(
                self.client.generation().max(generation),
                Some(look.id),
                "mutation request timed out after dispatch",
            ),
            WorkerError::Disconnected(message) => MutationReport::uncertain(
                self.client.generation().max(generation),
                Some(look.id),
                format!("worker disconnected during mutation: {message}"),
            ),
            WorkerError::Protocol(message) => MutationReport::uncertain(
                self.client.generation().max(generation),
                Some(look.id),
                format!("worker protocol error during mutation: {message}"),
            ),
            WorkerError::Cancelled => MutationReport::uncertain(
                self.client.generation().max(generation),
                Some(look.id),
                "mutation request was cancelled mid-flight",
            ),
            WorkerError::BusChanged(message) => MutationReport::uncertain(
                self.client.generation().max(generation),
                Some(look.id),
                format!("session bus changed during mutation: {message}"),
            ),
            WorkerError::Unavailable(message) => MutationReport::refused(
                self.client.generation().max(generation),
                Some(look.id),
                format!("AT-SPI provider unavailable: {message}"),
                "start the AT-SPI worker and re-observe the application",
            ),
        }
    }

    fn finish_ack(&mut self, look: &Look, ack: MutationAck, generation: u64) -> MutationReport {
        let look_id = Some(look.id);
        if !ack.started && !ack.returned {
            return MutationReport::refused(
                generation,
                look_id,
                "provider did not start the mutation",
                "re-observe the application; the mutation never started",
            );
        }
        if ack.started && !ack.returned {
            return MutationReport::uncertain(
                generation,
                look_id,
                "provider started the mutation but did not report returning",
            );
        }
        if !ack.started || !ack.accepted {
            return MutationReport::refused(
                generation,
                look_id,
                "provider declined the mutation",
                "re-observe the application before choosing another action",
            );
        }

        // The provider accepted the mutation. Now read back; a failed
        // read-back does not erase the acceptance.
        let readback = self.readback_for_look(look);
        let mut report = MutationReport::new(
            generation,
            look_id,
            true,
            ActionEffect::Unverifiable,
            DeliveryDisposition::DeliveredUnverified,
            "provider accepted the semantic action; effect not confirmed",
        );
        report.accepted = true;
        report.readback = Some(readback.clone());
        if let ReadbackValue::Unreadable { reason } = &readback {
            report.readback_error = Some(reason.clone());
            report.message =
                format!("provider accepted the semantic action, but read-back failed: {reason}");
            return report;
        }

        match (&look.action, &readback) {
            (LookAction::SetText { value }, ReadbackValue::Text { text, truncated }) => {
                if text == value && !truncated {
                    return self.confirmed(look, generation, readback);
                }
                if *truncated && value.starts_with(text.as_str()) {
                    report.message = "provider accepted set_text; read-back was truncated and \
                        cannot confirm the whole value"
                        .to_string();
                    return report;
                }
                let mut partial = MutationReport::new(
                    generation,
                    look_id,
                    false,
                    ActionEffect::Partial,
                    DeliveryDisposition::DeliveredUnverified,
                    format!(
                        "provider accepted set_text, but read-back text differs (got {} chars, \
                         expected {} chars)",
                        text.chars().count(),
                        value.chars().count()
                    ),
                );
                partial.accepted = true;
                partial.readback = Some(readback);
                partial.recovery = Some(
                    "inspect the field before retrying; the text was partially or differently \
                     applied"
                        .to_string(),
                );
                partial
            }
            (LookAction::SetValue { value }, ReadbackValue::Value { value: got, .. }) => {
                let tolerance = 1e-9 * value.abs().max(got.abs()).max(1.0);
                if (got - value).abs() <= tolerance {
                    return self.confirmed(look, generation, readback);
                }
                let mut partial = MutationReport::new(
                    generation,
                    look_id,
                    false,
                    ActionEffect::Partial,
                    DeliveryDisposition::DeliveredUnverified,
                    format!("provider accepted set_value, but read-back value {got} differs from {value}"),
                );
                partial.accepted = true;
                partial.readback = Some(readback);
                partial.recovery = Some(
                    "inspect the value control before retrying; the value may have been clamped \
                     or partially applied"
                        .to_string(),
                );
                partial
            }
            (LookAction::Focus, ReadbackValue::Node { states }) => match states.focused {
                Some(true) => self.confirmed(look, generation, readback),
                Some(false) => self.noop(look, generation, readback, "focus did not change"),
                None => report,
            },
            (
                LookAction::Semantic {
                    semantic: SemanticAction::Select,
                },
                ReadbackValue::Node { states },
            ) => match states.selected {
                Some(true) => self.confirmed(look, generation, readback),
                Some(false) => self.noop(look, generation, readback, "selection did not change"),
                None => report,
            },
            (
                LookAction::Semantic {
                    semantic: SemanticAction::Expand,
                },
                ReadbackValue::Node { states },
            ) => match states.expanded {
                Some(true) => self.confirmed(look, generation, readback),
                Some(false) => self.noop(look, generation, readback, "element did not expand"),
                None => report,
            },
            (
                LookAction::Semantic {
                    semantic: SemanticAction::Collapse,
                },
                ReadbackValue::Node { states },
            ) => match (states.expanded, states.expandable) {
                (Some(false), Some(true)) => self.confirmed(look, generation, readback),
                (Some(true), _) => self.noop(look, generation, readback, "element stayed expanded"),
                _ => report,
            },
            (LookAction::SetSelected { selected }, ReadbackValue::Node { states }) => {
                match states.selected {
                    Some(actual) if actual == *selected => {
                        self.confirmed(look, generation, readback)
                    }
                    Some(_) => self.noop(look, generation, readback, "selection did not change"),
                    None => report,
                }
            }
            (LookAction::Semantic { .. }, ReadbackValue::Node { states }) => {
                let changed = states.checked != look.before_states.checked
                    || states.selected != look.before_states.selected
                    || states.expanded != look.before_states.expanded
                    || states.focused != look.before_states.focused;
                if changed {
                    self.confirmed(look, generation, readback)
                } else {
                    report
                }
            }
            _ => report,
        }
    }

    fn confirmed(&self, look: &Look, generation: u64, readback: ReadbackValue) -> MutationReport {
        let mut report = MutationReport::new(
            generation,
            Some(look.id),
            true,
            ActionEffect::Confirmed,
            DeliveryDisposition::DeliveredVerified,
            format!("semantic action {} confirmed by read-back", look.action.describe()),
        );
        report.accepted = true;
        report.readback = Some(readback);
        report
    }

    fn noop(
        &self,
        look: &Look,
        generation: u64,
        readback: ReadbackValue,
        detail: &str,
    ) -> MutationReport {
        let mut report = MutationReport::new(
            generation,
            Some(look.id),
            false,
            ActionEffect::SuspectedNoop,
            DeliveryDisposition::DeliveredUnverified,
            format!("provider accepted {}, but read-back says {detail}", look.action.describe()),
        );
        report.accepted = true;
        report.readback = Some(readback);
        report.recovery = Some(
            "re-observe the application; the action was accepted but its effect was not observed"
                .to_string(),
        );
        report
    }

    fn readback_for_look(&mut self, look: &Look) -> ReadbackValue {
        let token = look.element_token.clone();
        match &look.action {
            LookAction::SetText { value } => {
                let max_chars = value.chars().count().clamp(1, 65_536) as u32;
                self.readback_text(&token, max_chars)
            }
            LookAction::SetValue { .. } => self.readback_value(&token),
            LookAction::Focus | LookAction::Semantic { .. } | LookAction::SetSelected { .. } => {
                self.readback_node(&token)
            }
        }
    }

    // ── Read-back ─────────────────────────────────────────────────────────

    /// Read text from a node. Protected or unknown nodes and any failed read
    /// return `Unreadable` rather than an empty string.
    pub fn readback_text(&mut self, token: &str, max_chars: u32) -> ReadbackValue {
        if let Some(meta) = self.meta.get(token) {
            if meta.generation != self.client.generation()
                || meta.worker_slot != self.client.worker_slot()
            {
                return ReadbackValue::unreadable("element belongs to an older generation");
            }
            if is_protected_node(&meta.node) {
                return ReadbackValue::unreadable("protected control: text is not readable");
            }
        }
        if let Err(error) = self.ensure_ready() {
            return ReadbackValue::unreadable(error.to_string());
        }
        match self.call_worker(
            WorkerOp::ReadText {
                token: token.to_string(),
                max_chars,
            },
            None,
        ) {
            Ok(response) => match decode_payload::<ReadTextPayload>(&response) {
                Ok(payload) => ReadbackValue::Text {
                    text: payload.text,
                    truncated: payload.truncated,
                },
                Err(error) => ReadbackValue::unreadable(error.to_string()),
            },
            Err(error) => ReadbackValue::unreadable(error.to_string()),
        }
    }

    /// Read a numeric value from a node. Protected nodes and failures are
    /// `Unreadable`.
    pub fn readback_value(&mut self, token: &str) -> ReadbackValue {
        if let Some(meta) = self.meta.get(token) {
            if meta.generation != self.client.generation()
                || meta.worker_slot != self.client.worker_slot()
            {
                return ReadbackValue::unreadable("element belongs to an older generation");
            }
            if is_protected_node(&meta.node) {
                return ReadbackValue::unreadable("protected control: value is not readable");
            }
        }
        if let Err(error) = self.ensure_ready() {
            return ReadbackValue::unreadable(error.to_string());
        }
        match self.call_worker(WorkerOp::ReadValue { token: token.to_string() }, None) {
            Ok(response) => match decode_payload::<ReadValuePayload>(&response) {
                Ok(payload) => ReadbackValue::Value {
                    value: payload.value,
                    read_only: payload.read_only,
                },
                Err(error) => ReadbackValue::unreadable(error.to_string()),
            },
            Err(error) => ReadbackValue::unreadable(error.to_string()),
        }
    }

    /// Read back a node's states. Protected nodes are refused here too.
    pub fn readback_node(&mut self, token: &str) -> ReadbackValue {
        if let Some(meta) = self.meta.get(token) {
            if meta.generation != self.client.generation()
                || meta.worker_slot != self.client.worker_slot()
            {
                return ReadbackValue::unreadable("element belongs to an older generation");
            }
            if is_protected_node(&meta.node) {
                return ReadbackValue::unreadable("protected control: state is not readable");
            }
        }
        if let Err(error) = self.ensure_ready() {
            return ReadbackValue::unreadable(error.to_string());
        }
        match self.call_worker(WorkerOp::GetNode { token: token.to_string() }, None) {
            Ok(response) => match decode_payload::<RawNode>(&response) {
                Ok(node) => {
                    if is_protected_node(&node) {
                        return ReadbackValue::unreadable(
                            "protected control: state is not readable",
                        );
                    }
                    ReadbackValue::Node { states: node.states }
                }
                Err(error) => ReadbackValue::unreadable(error.to_string()),
            },
            Err(error) => ReadbackValue::unreadable(error.to_string()),
        }
    }

    // ── Exact element lookup helper ───────────────────────────────────────

    /// Resolve an element id (from [`element_id`]) to its raw summary, when
    /// the id still names a live generation/worker-slot element.
    pub fn node_for_id(&self, id: &str) -> Result<RawNode, AtspiError> {
        let (generation, worker_slot, token) =
            parse_element_id(id).ok_or_else(|| AtspiError::UnknownElement(id.to_string()))?;
        if generation != self.client.generation() || worker_slot != self.client.worker_slot() {
            return Err(AtspiError::StaleLook(format!(
                "element id {id} belongs to an older AT-SPI generation"
            )));
        }
        let meta = self.meta_for(&token)?;
        Ok(meta.node.clone())
    }
}

fn decode_payload<T: serde::de::DeserializeOwned>(
    response: &WorkerResponse,
) -> Result<T, AtspiError> {
    serde_json::from_value(response.payload.clone())
        .map_err(|e| AtspiError::Protocol(format!("worker payload: {e}")))
}

/// Process-wide persistent semantic AT-SPI service shared by the adapters and
/// the Linux accessibility tools. One worker per process means looks created
/// by an adapter remain valid across tool calls and are invalidated together
/// on a restart or session-bus change.
static SHARED_SERVICE: OnceLock<Mutex<AtspiService>> = OnceLock::new();

/// Lock the shared service, spawning and handshaking the worker on first use.
///
/// The returned guard is a `std` mutex guard for short synchronous service
/// calls only: never hold it across an `.await`.
pub fn shared_service() -> MutexGuard<'static, AtspiService> {
    let service = SHARED_SERVICE.get_or_init(|| {
        let mut service = AtspiService::connect();
        let _ = service.start();
        Mutex::new(service)
    });
    service
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

// Root selector type lives with the worker protocol; re-export for callers of
// the semantic layer without making them import the worker module.
pub use super::atspi_worker::RootSelector;

fn proc_starttime(pid: i32) -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        super::x11_native::parse_proc_stat(pid, &stat).map(|identity| identity.generation)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform_linux::atspi_worker::{
        test_support::{hello_ok, ready_env},
        FakeWorkerTransport, WorkerRequest, WorkerResponse,
    };
    use crate::types::{ActionEffect, DeliveryDisposition, RetryDisposition, Rung};
    use serde_json::{json, Value};
    use std::sync::{Arc, Mutex};

    #[derive(Debug, Clone)]
    enum MutationMode {
        Accept,
        Decline,
        Error {
            started: Option<bool>,
            returned: Option<bool>,
            message: String,
        },
        Timeout,
        StartedNotReturned,
    }

    #[derive(Debug, Clone)]
    struct FakeNode {
        role: String,
        name: String,
        protected: bool,
        states: NodeStates,
        interfaces: NodeInterfaces,
        actions: Vec<RawAction>,
        children: Vec<String>,
        text: String,
        value: f64,
        read_only: bool,
        noop: bool,
    }

    impl FakeNode {
        fn new(role: &str) -> Self {
            Self {
                role: role.to_string(),
                name: String::new(),
                protected: false,
                states: NodeStates::default(),
                interfaces: NodeInterfaces::default(),
                actions: Vec::new(),
                children: Vec::new(),
                text: String::new(),
                value: 0.0,
                read_only: false,
                noop: false,
            }
        }

        fn named(mut self, name: &str) -> Self {
            self.name = name.to_string();
            self
        }

        fn protected(mut self) -> Self {
            self.protected = true;
            self
        }

        fn action(mut self, index: u32, name: &str) -> Self {
            self.actions
                .push(RawAction { index, name: name.to_string() });
            self
        }

        fn child(mut self, token: &str) -> Self {
            self.children.push(token.to_string());
            self
        }

        fn editable(mut self, text: &str) -> Self {
            self.interfaces.editable_text = true;
            self.states.editable = Some(true);
            self.text = text.to_string();
            self
        }

        fn value(mut self, value: f64) -> Self {
            self.interfaces.value = true;
            self.value = value;
            self
        }

        fn component(mut self, focusable: bool) -> Self {
            self.interfaces.component = true;
            self.states.focusable = Some(focusable);
            self
        }
    }

    #[derive(Debug, Clone)]
    struct FakeApp {
        token: String,
        app_pid: Option<i32>,
        name: Option<String>,
        accessible_id: Option<String>,
        process_generation: Option<u64>,
    }

    #[derive(Debug)]
    struct FakeState {
        nodes: HashMap<String, FakeNode>,
        apps: Vec<FakeApp>,
        mutation_mode: MutationMode,
        fail_read_text: bool,
        fail_read_value: bool,
        fail_get_node: bool,
        fail_release: bool,
        resolve_override: Option<Value>,
        calls: Vec<String>,
        released: Vec<String>,
    }

    impl Default for FakeState {
        fn default() -> Self {
            Self {
                nodes: HashMap::new(),
                apps: Vec::new(),
                mutation_mode: MutationMode::Accept,
                fail_read_text: false,
                fail_read_value: false,
                fail_get_node: false,
                fail_release: false,
                resolve_override: None,
                calls: Vec::new(),
                released: Vec::new(),
            }
        }
    }

    impl FakeState {
        fn node(&mut self, token: &str, node: FakeNode) {
            self.nodes.insert(token.to_string(), node);
        }

        fn app(&mut self, app: FakeApp) {
            self.apps.push(app);
        }

        fn summary(&self, token: &str) -> Result<Value, WorkerError> {
            let node = self
                .nodes
                .get(token)
                .ok_or_else(|| WorkerError::Remote(format!("unknown token {token:?}")))?;
            let raw = RawNode {
                token: token.to_string(),
                role: node.role.clone(),
                name: node.name.clone(),
                protected: node.protected,
                states: node.states.clone(),
                interfaces: node.interfaces.clone(),
                actions: node.actions.clone(),
                child_count: Some(node.children.len() as u32),
                bounds: None,
            };
            Ok(serde_json::to_value(raw).unwrap())
        }

        fn apply_mutation(&mut self, op: &WorkerOp) {
            match op {
                WorkerOp::DoAction { token, name, .. } => {
                    let Some(node) = self.nodes.get_mut(token) else {
                        return;
                    };
                    if node.noop {
                        return;
                    }
                    match normalize_action_name(name).as_str() {
                        "click" | "press" | "toggle" | "check" => {
                            node.states.checked = Some(true);
                        }
                        "select" => node.states.selected = Some(true),
                        "expand" => {
                            node.states.expanded = Some(true);
                            node.states.expandable = Some(true);
                        }
                        "collapse" => {
                            node.states.expanded = Some(false);
                            node.states.expandable = Some(true);
                        }
                        "increment" => node.value += 1.0,
                        "decrement" => node.value -= 1.0,
                        _ => {}
                    }
                }
                WorkerOp::SetText { token, text } => {
                    if let Some(node) = self.nodes.get_mut(token) {
                        if !node.noop {
                            node.text = text.clone();
                        }
                    }
                }
                WorkerOp::SetValue { token, value } => {
                    if let Some(node) = self.nodes.get_mut(token) {
                        if !node.noop {
                            node.value = *value;
                        }
                    }
                }
                WorkerOp::SetSelected { token, selected } => {
                    if let Some(node) = self.nodes.get_mut(token) {
                        if !node.noop {
                            node.states.selected = Some(*selected);
                        }
                    }
                }
                WorkerOp::GrabFocus { token } => {
                    if let Some(node) = self.nodes.get_mut(token) {
                        if !node.noop {
                            node.states.focused = Some(true);
                        }
                    }
                }
                _ => {}
            }
        }

        fn mutation(&mut self, req: &WorkerRequest) -> Result<WorkerResponse, WorkerError> {
            let mode = self.mutation_mode.clone();
            match mode {
                MutationMode::Timeout => Err(WorkerError::Timeout),
                MutationMode::Error { started, returned, message } => Ok(WorkerResponse {
                    id: req.id,
                    ok: false,
                    error: Some(message),
                    payload: json!({ "started": started, "returned": returned }),
                }),
                MutationMode::StartedNotReturned => Ok(WorkerResponse {
                    id: req.id,
                    ok: true,
                    error: None,
                    payload: json!({ "started": true, "returned": false, "accepted": false }),
                }),
                MutationMode::Accept => {
                    self.apply_mutation(&req.op);
                    Ok(WorkerResponse {
                        id: req.id,
                        ok: true,
                        error: None,
                        payload: json!({ "started": true, "returned": true, "accepted": true }),
                    })
                }
                MutationMode::Decline => Ok(WorkerResponse {
                    id: req.id,
                    ok: true,
                    error: None,
                    payload: json!({ "started": true, "returned": true, "accepted": false }),
                }),
            }
        }

        fn respond(&mut self, req: &WorkerRequest) -> Result<WorkerResponse, WorkerError> {
            if matches!(req.op, WorkerOp::Hello) {
                return Ok(hello_ok(req.id));
            }
            match &req.op {
                WorkerOp::ResolveApp { selector } => {
                    self.calls.push("resolve_app".to_string());
                    if let Some(value) = &self.resolve_override {
                        return Ok(ok_response(req.id, value.clone()));
                    }
                    if let Some(token) = &selector.window_token {
                        if !self.nodes.contains_key(token) {
                            return Err(WorkerError::Remote(format!(
                                "window token {token:?} is not live"
                            )));
                        }
                        let app = self.apps.iter().find(|a| &a.token == token);
                        return Ok(ok_response(
                            req.id,
                            json!({
                                "token": token,
                                "name": app.and_then(|a| a.name.clone()),
                                "app_pid": app.and_then(|a| a.app_pid),
                                "accessible_id": app.and_then(|a| a.accessible_id.clone()),
                                "process_generation": app.and_then(|a| a.process_generation),
                            }),
                        ));
                    }
                    let matches: Vec<&FakeApp> = self
                        .apps
                        .iter()
                        .filter(|app| {
                            selector
                                .app_pid
                                .map(|pid| app.app_pid == Some(pid))
                                .unwrap_or(true)
                                && selector
                                    .accessible_id
                                    .as_deref()
                                    .map(|id| app.accessible_id.as_deref() == Some(id))
                                    .unwrap_or(true)
                                && selector
                                    .app_name
                                    .as_deref()
                                    .map(|name| app.name.as_deref() == Some(name))
                                    .unwrap_or(true)
                                && selector
                                    .process_generation
                                    .map(|gen| app.process_generation == Some(gen))
                                    .unwrap_or(true)
                        })
                        .collect();
                    match matches.as_slice() {
                        [] => Err(WorkerError::Remote(
                            "no application root matches the exact selector".to_string(),
                        )),
                        [app] => Ok(ok_response(
                            req.id,
                            json!({
                                "token": app.token,
                                "name": app.name,
                                "app_pid": app.app_pid,
                                "accessible_id": app.accessible_id,
                                "process_generation": app.process_generation,
                            }),
                        )),
                        many => Err(WorkerError::Remote(format!(
                            "ambiguous root selector matched {} applications",
                            many.len()
                        ))),
                    }
                }
                WorkerOp::GetNode { token } => {
                    self.calls.push(format!("get_node:{token}"));
                    if self.fail_get_node {
                        return Err(WorkerError::Remote("read-back node failed".to_string()));
                    }
                    Ok(ok_response(req.id, self.summary(token)?))
                }
                WorkerOp::GetChildren { token, start, count } => {
                    self.calls
                        .push(format!("get_children:{token}:{start}:{count}"));
                    let node = self
                        .nodes
                        .get(token)
                        .ok_or_else(|| WorkerError::Remote(format!("unknown token {token:?}")))?;
                    let total = node.children.len() as u32;
                    let mut children = Vec::new();
                    let end = (*start as usize)
                        .saturating_add(*count as usize)
                        .min(node.children.len());
                    for idx in (*start as usize)..end {
                        if let Some(child_token) = node.children.get(idx) {
                            if let Ok(value) = self.summary(child_token) {
                                children.push(value);
                            }
                        }
                    }
                    Ok(ok_response(req.id, json!({ "total": total, "children": children })))
                }
                WorkerOp::DoAction { token, index, name } => {
                    self.calls.push(format!("do_action:{token}:{index}:{name}"));
                    self.mutation(req)
                }
                WorkerOp::SetText { token, text } => {
                    self.calls.push(format!("set_text:{token}:{text}"));
                    self.mutation(req)
                }
                WorkerOp::SetValue { token, value } => {
                    self.calls.push(format!("set_value:{token}:{value}"));
                    self.mutation(req)
                }
                WorkerOp::SetSelected { token, selected } => {
                    self.calls.push(format!("set_selected:{token}:{selected}"));
                    self.mutation(req)
                }
                WorkerOp::GrabFocus { token } => {
                    self.calls.push(format!("grab_focus:{token}"));
                    self.mutation(req)
                }
                WorkerOp::ReadText { token, max_chars } => {
                    self.calls.push(format!("read_text:{token}:{max_chars}"));
                    if self.fail_read_text {
                        return Err(WorkerError::Remote("read_text failed".to_string()));
                    }
                    let node = self
                        .nodes
                        .get(token)
                        .ok_or_else(|| WorkerError::Remote(format!("unknown token {token:?}")))?;
                    if node.protected {
                        return Err(WorkerError::Remote(
                            "protected text is not readable".to_string(),
                        ));
                    }
                    let total = node.text.chars().count();
                    let limit = *max_chars as usize;
                    let text: String = node.text.chars().take(limit).collect();
                    Ok(ok_response(req.id, json!({ "text": text, "truncated": total > limit })))
                }
                WorkerOp::ReadValue { token } => {
                    self.calls.push(format!("read_value:{token}"));
                    if self.fail_read_value {
                        return Err(WorkerError::Remote("read_value failed".to_string()));
                    }
                    let node = self
                        .nodes
                        .get(token)
                        .ok_or_else(|| WorkerError::Remote(format!("unknown token {token:?}")))?;
                    if node.protected {
                        return Err(WorkerError::Remote(
                            "protected value is not readable".to_string(),
                        ));
                    }
                    Ok(ok_response(
                        req.id,
                        json!({ "value": node.value, "read_only": node.read_only }),
                    ))
                }
                WorkerOp::Release { token } => {
                    self.calls.push(format!("release:{token}"));
                    if self.fail_release {
                        return Err(WorkerError::Remote("release failed".to_string()));
                    }
                    self.released.push(token.clone());
                    Ok(ok_response(req.id, json!({ "released": token })))
                }
                WorkerOp::Cancel { target_request_id } => {
                    Ok(ok_response(req.id, json!({ "cancelled": target_request_id })))
                }
                WorkerOp::Hello => unreachable!("hello handled above"),
            }
        }
    }

    fn ok_response(id: u64, payload: Value) -> WorkerResponse {
        WorkerResponse {
            id,
            ok: true,
            error: None,
            payload,
        }
    }

    fn service_with_state(state: Arc<Mutex<FakeState>>) -> AtspiService {
        let shared = state.clone();
        let transport = FakeWorkerTransport::new(move |req| shared.lock().unwrap().respond(req));
        let mut service = AtspiService::with_transport(Box::new(transport), ready_env());
        let readiness = service.start();
        assert!(readiness.ready, "fake service should be ready: {readiness:?}");
        service
    }

    fn demo_state() -> Arc<Mutex<FakeState>> {
        let state = Arc::new(Mutex::new(FakeState::default()));
        {
            let mut s = state.lock().unwrap();
            s.node(
                "app",
                FakeNode::new("application")
                    .named("Demo")
                    .child("btn")
                    .child("win"),
            );
            s.node(
                "btn",
                FakeNode::new("push button")
                    .named("Save")
                    .action(3, "click")
                    .component(true),
            );
            s.node("win", FakeNode::new("frame").named("Main Window").child("btn"));
            s.app(FakeApp {
                token: "app".to_string(),
                app_pid: Some(4242),
                name: Some("Demo".to_string()),
                accessible_id: Some("app-access-id".to_string()),
                process_generation: Some(99),
            });
        }
        state
    }

    #[test]
    fn readiness_requires_environment_and_worker_hello() {
        let fake = FakeWorkerTransport::new(|req| Ok(hello_ok(req.id)));
        let mut env = ready_env();
        env.bus_address = None;
        let mut service = AtspiService::with_transport(Box::new(fake), env);
        let readiness = service.start();
        assert!(!readiness.ready);
        assert!(readiness
            .reasons
            .iter()
            .any(|r| r.contains("DBUS_SESSION_BUS_ADDRESS")));

        let unavailable =
            FakeWorkerTransport::new(|_| Err(WorkerError::Unavailable("no bus".into())));
        let mut service = AtspiService::with_transport(Box::new(unavailable), ready_env());
        let readiness = service.start();
        assert!(!readiness.ready);
        assert!(readiness.reasons.iter().any(|r| r.contains("no bus")));
        assert!(!service.is_ready());
        assert!(service.diagnostics().error.is_some());

        let err = service
            .read_tree(&RootSelector::by_pid(1), &TreeLimits::default())
            .unwrap_err();
        assert!(matches!(err, AtspiError::NotReady(_) | AtspiError::Worker(_)));
    }

    #[test]
    fn readiness_reports_live_generation_and_worker_slot() {
        let fake = FakeWorkerTransport::new(|req| Ok(hello_ok(req.id)));
        let mut service = AtspiService::with_transport(Box::new(fake), ready_env());
        let started = service.start();
        assert!(started.ready);
        assert!(started.generation > 0);
        assert!(started.worker_slot > 0);
        let ready = service.readiness();
        assert!(ready.ready);
        assert_eq!(ready.generation, service.generation());
        assert_eq!(ready.worker_slot, service.worker_slot());
        assert_eq!(ready.registry_children, Some(2));
    }

    #[test]
    fn semantic_looks_cover_extended_actions_and_refuse_unsupported_ones() {
        let state = Arc::new(Mutex::new(FakeState::default()));
        {
            let mut s = state.lock().unwrap();
            s.node("app", FakeNode::new("application").named("Demo").child("ctl"));
            s.node(
                "ctl",
                FakeNode::new("split button")
                    .named("Control")
                    .action(0, "select")
                    .action(1, "expand")
                    .action(2, "collapse")
                    .action(3, "increment")
                    .action(4, "decrement")
                    .action(5, "show-menu")
                    .action(6, "scroll-up")
                    .action(7, "scroll-down")
                    .action(8, "scroll-left")
                    .action(9, "scroll-right"),
            );
            s.app(FakeApp {
                token: "app".to_string(),
                app_pid: Some(4242),
                name: Some("Demo".to_string()),
                accessible_id: None,
                process_generation: Some(1),
            });
        }
        let mut service = service_with_state(state);
        let tree = service
            .read_tree(&RootSelector::by_pid(4242), &TreeLimits::default())
            .unwrap();
        let _ = tree;
        let token = "ctl";
        for action in [
            AxAction::Select,
            AxAction::Expand,
            AxAction::Collapse,
            AxAction::Increment,
            AxAction::Decrement,
            AxAction::ShowMenu,
            AxAction::Scroll { direction: ScrollDirection::Up },
            AxAction::Scroll {
                direction: ScrollDirection::Down,
            },
            AxAction::Scroll {
                direction: ScrollDirection::Left,
            },
            AxAction::Scroll {
                direction: ScrollDirection::Right,
            },
        ] {
            let look = service
                .look_for_ax_action(&token, &action)
                .unwrap_or_else(|e| panic!("{action:?}: {e:?}"));
            assert_eq!(
                look.action,
                match action {
                    AxAction::Select => LookAction::Semantic {
                        semantic: SemanticAction::Select
                    },
                    AxAction::Expand => LookAction::Semantic {
                        semantic: SemanticAction::Expand
                    },
                    AxAction::Collapse => LookAction::Semantic {
                        semantic: SemanticAction::Collapse
                    },
                    AxAction::Increment => LookAction::Semantic {
                        semantic: SemanticAction::Increment
                    },
                    AxAction::Decrement => LookAction::Semantic {
                        semantic: SemanticAction::Decrement
                    },
                    AxAction::ShowMenu => LookAction::Semantic {
                        semantic: SemanticAction::ShowMenu
                    },
                    AxAction::Scroll { direction: ScrollDirection::Up } => {
                        LookAction::Semantic {
                            semantic: SemanticAction::ScrollUp,
                        }
                    }
                    AxAction::Scroll {
                        direction: ScrollDirection::Down,
                    } => {
                        LookAction::Semantic {
                            semantic: SemanticAction::ScrollDown,
                        }
                    }
                    AxAction::Scroll {
                        direction: ScrollDirection::Left,
                    } => {
                        LookAction::Semantic {
                            semantic: SemanticAction::ScrollLeft,
                        }
                    }
                    AxAction::Scroll {
                        direction: ScrollDirection::Right,
                    } => {
                        LookAction::Semantic {
                            semantic: SemanticAction::ScrollRight,
                        }
                    }
                    _ => unreachable!(),
                }
            );
        }
        for action in [AxAction::AddToSelection, AxAction::RemoveFromSelection] {
            assert!(matches!(
                service.look_for_ax_action(&token, &action),
                Err(AtspiError::UnsupportedAction(_))
            ));
        }
    }

    #[test]
    fn selection_interface_maps_add_remove_and_select_fallback() {
        let state = Arc::new(Mutex::new(FakeState::default()));
        {
            let mut s = state.lock().unwrap();
            s.node("app", FakeNode::new("application").named("Demo").child("item"));
            let mut item = FakeNode::new("list item").named("Item One");
            item.interfaces.selection = true;
            s.node("item", item);
            s.app(FakeApp {
                token: "app".to_string(),
                app_pid: Some(4242),
                name: Some("Demo".to_string()),
                accessible_id: None,
                process_generation: Some(1),
            });
        }
        let mut service = service_with_state(state);
        let _ = service
            .read_tree(&RootSelector::by_pid(4242), &TreeLimits::default())
            .unwrap();
        for (action, expected) in [
            (AxAction::Select, true),
            (AxAction::AddToSelection, true),
            (AxAction::RemoveFromSelection, false),
        ] {
            let look = service
                .look_for_ax_action("item", &action)
                .unwrap_or_else(|e| panic!("{action:?}: {e:?}"));
            assert_eq!(look.action, LookAction::SetSelected { selected: expected });
        }
    }

    #[test]
    fn map_actions_omits_unknown_and_ambiguous_semantics() {
        let actions = vec![
            RawAction {
                index: 10,
                name: "click".into(),
            },
            RawAction {
                index: 11,
                name: "toggle".into(),
            },
            RawAction {
                index: 12,
                name: "activate".into(),
            },
            RawAction {
                index: 13,
                name: "Invoke".into(),
            },
            RawAction { index: 14, name: "jump".into() },
            RawAction {
                index: 15,
                name: "show-menu".into(),
            },
            RawAction {
                index: 16,
                name: "popup-menu".into(),
            },
            RawAction {
                index: 17,
                name: "scroll-up".into(),
            },
            RawAction {
                index: 18,
                name: "Select".into(),
            },
        ];
        let map = map_actions(&actions);
        assert_eq!(map.mapped.len(), 2);
        assert_eq!(map.omitted_unknown, 1);
        assert_eq!(map.omitted_ambiguous, 6);
        let scroll = map.get(SemanticAction::ScrollUp).unwrap();
        assert_eq!(scroll.index, 17);
        assert_eq!(scroll.name, "scroll-up");
        assert_eq!(map.get(SemanticAction::Press), None);
        assert_eq!(map.get(SemanticAction::Invoke), None);
        assert_eq!(map.get(SemanticAction::ShowMenu), None);
        assert_eq!(map.get(SemanticAction::Select).unwrap().index, 18);
    }

    #[test]
    fn advertised_actions_follow_capabilities_not_roles() {
        let mut node = RawNode::new("n", "some unknown role")
            .with_name("box")
            .with_children(0);
        node.actions = vec![
            RawAction { index: 0, name: "click".into() },
            RawAction {
                index: 1,
                name: "mystery".into(),
            },
        ];
        node.interfaces.component = true;
        node.states.focusable = Some(true);
        node.interfaces.editable_text = true;
        node.states.editable = Some(true);
        node.interfaces.value = true;
        node.states.read_only = Some(false);
        let names = advertised_actions(&node);
        for expected in ["press", "grab-focus", "set_text", "set-value"] {
            assert!(names.contains(&expected.to_string()), "missing {expected}: {names:?}");
        }
        assert!(!names.contains(&"mystery".to_string()));

        node.states.read_only = Some(true);
        let names = advertised_actions(&node);
        assert!(!names.contains(&"set_text".to_string()));
        assert!(!names.contains(&"set-value".to_string()));
        assert!(names.contains(&"grab-focus".to_string()));

        node.states.read_only = Some(false);
        node.interfaces.component = false;
        node.interfaces.editable_text = false;
        node.interfaces.value = false;
        node.actions = vec![RawAction { index: 0, name: "jump".into() }];
        assert!(advertised_actions(&node).is_empty());

        let protected = RawNode::new("p", "push button")
            .protected()
            .with_name("secret")
            .with_children(0);
        assert!(advertised_actions(&protected).is_empty());
    }

    #[test]
    fn exact_root_is_verified_and_ambiguous_or_none_is_rejected() {
        let state = demo_state();
        let mut service = service_with_state(state.clone());
        let tree = service
            .read_tree(&RootSelector::by_pid(4242), &TreeLimits::default())
            .unwrap();
        assert_eq!(tree.root_token, "app");
        assert_eq!(tree.roots[0].role, "application");
        assert_eq!(tree.roots[0].label.as_deref(), Some("Demo"));
        assert_eq!(tree.roots[0].children.len(), 2);
        assert!(tree.is_complete());

        let tree = service
            .read_tree(
                &RootSelector::by_pid(4242).with_process_generation(99),
                &TreeLimits::default(),
            )
            .unwrap();
        assert_eq!(tree.generation, service.generation());

        let err = service
            .read_tree(
                &RootSelector::by_pid(4242).with_process_generation(100),
                &TreeLimits::default(),
            )
            .unwrap_err();
        assert!(matches!(err, AtspiError::Worker(WorkerError::Remote(_))), "{err:?}");

        let tree = service
            .read_tree(&RootSelector::by_accessible_id("app-access-id"), &TreeLimits::default())
            .unwrap();
        assert_eq!(tree.root_token, "app");
        let err = service
            .read_tree(
                &RootSelector {
                    accessible_id: Some("other".into()),
                    ..Default::default()
                },
                &TreeLimits::default(),
            )
            .unwrap_err();
        assert!(matches!(err, AtspiError::Worker(WorkerError::Remote(_))));

        let by_name = service
            .read_tree(
                &RootSelector {
                    app_name: Some("Demo".into()),
                    ..Default::default()
                },
                &TreeLimits::default(),
            )
            .unwrap();
        assert_eq!(by_name.root_token, "app");

        let window = service
            .read_tree(&RootSelector::by_window_token("win"), &TreeLimits::default())
            .unwrap();
        assert_eq!(window.root_token, "win");

        let err = service
            .read_tree(&RootSelector::default(), &TreeLimits::default())
            .unwrap_err();
        assert!(matches!(err, AtspiError::InvalidSelector(_)));

        // Wrong pid in the worker response cannot be papered over by choosing
        // another app: the client re-verifies every requested criterion.
        let original = state.lock().unwrap().resolve_override.take();
        state.lock().unwrap().resolve_override = Some(json!({
            "token": "app",
            "name": "Demo",
            "app_pid": 9999,
            "accessible_id": "app-access-id",
            "process_generation": 99
        }));
        let err = service
            .read_tree(&RootSelector::by_pid(4242), &TreeLimits::default())
            .unwrap_err();
        assert!(matches!(err, AtspiError::RootMismatch(_)), "{err:?}");
        state.lock().unwrap().resolve_override = Some(json!({
            "token": "app",
            "name": "Demo",
            "app_pid": 4242,
            "accessible_id": "app-access-id",
            "process_generation": 100
        }));
        let err = service
            .read_tree(
                &RootSelector::by_pid(4242).with_process_generation(99),
                &TreeLimits::default(),
            )
            .unwrap_err();
        assert!(matches!(err, AtspiError::RootMismatch(_)), "{err:?}");
        state.lock().unwrap().resolve_override = original;

        // Two apps matching the selector must be an explicit ambiguity error.
        state.lock().unwrap().app(FakeApp {
            token: "app2".into(),
            app_pid: Some(4242),
            name: Some("Demo2".into()),
            accessible_id: Some("other".into()),
            process_generation: Some(99),
        });
        let err = service
            .read_tree(&RootSelector::by_pid(4242), &TreeLimits::default())
            .unwrap_err();
        assert!(matches!(err, AtspiError::Worker(WorkerError::Remote(_))), "{err:?}");
    }

    #[test]
    fn bounded_traversal_reports_truncation_frontier_and_field_limit() {
        let state = Arc::new(Mutex::new(FakeState::default()));
        {
            let mut s = state.lock().unwrap();
            let mut app = FakeNode::new("application").named("LongApplicationName");
            for idx in 0..5 {
                let token = format!("c{idx}");
                app.children.push(token.clone());
                s.node(&token, FakeNode::new("push button").named("Child"));
            }
            s.node("app", app);
            s.app(FakeApp {
                token: "app".into(),
                app_pid: Some(7),
                name: Some("LongApplicationName".into()),
                accessible_id: None,
                process_generation: Some(1),
            });
        }
        let mut service = service_with_state(state.clone());

        let limits = TreeLimits {
            max_nodes: 3,
            max_children_per_batch: 64,
            ..TreeLimits::default()
        };
        let tree = service
            .read_tree(&RootSelector::by_pid(7), &limits)
            .unwrap();
        assert_eq!(tree.nodes_read, 3);
        assert_eq!(tree.roots[0].children.len(), 2);
        assert_eq!(tree.roots[0].children_count, Some(5));
        assert!(tree.roots[0].truncated);
        assert!(tree.truncated);
        assert_eq!(tree.frontier_remaining, 3);
        assert!(!tree.is_complete());
        assert_eq!(tree.roots[0].id, element_id(tree.generation, service.worker_slot(), "app"));
        let diag = service.diagnostics();
        assert!(diag.truncated);
        assert_eq!(diag.frontier_remaining, 3);
        assert_eq!(diag.nodes_read, Some(3));
        assert_eq!(
            parse_element_id(&tree.roots[0].id),
            Some((tree.generation, service.worker_slot(), "app".to_string()))
        );

        // Batched reads in several pages still see the whole tree.
        let limits = TreeLimits {
            max_children_per_batch: 2,
            ..TreeLimits::default()
        };
        let tree = service
            .read_tree(&RootSelector::by_pid(7), &limits)
            .unwrap();
        assert_eq!(tree.roots[0].children.len(), 5);
        assert!(tree.is_complete());
        assert!(!tree.truncated);
        assert_eq!(tree.frontier_remaining, 0);

        let limits = TreeLimits {
            max_name_chars: 8,
            ..TreeLimits::default()
        };
        let tree = service
            .read_tree(&RootSelector::by_pid(7), &limits)
            .unwrap();
        assert_eq!(tree.roots[0].label.as_deref(), Some("LongAppl"));
        assert!(tree.field_limit_hit);
        assert!(tree.roots[0].truncated);
        assert!(tree.truncated);
        assert!(!tree.is_complete());
        assert!(service.diagnostics().field_limit_hit);

        let err = service
            .read_tree(
                &RootSelector::by_pid(7),
                &TreeLimits {
                    max_nodes: 0,
                    ..TreeLimits::default()
                },
            )
            .unwrap_err();
        assert!(matches!(err, AtspiError::InvalidLimits(_)));
        assert!(state
            .lock()
            .unwrap()
            .calls
            .iter()
            .any(|c| c.starts_with("get_children:app:2:2")));
    }

    #[test]
    fn depth_limit_marks_the_cut_branch() {
        let state = Arc::new(Mutex::new(FakeState::default()));
        {
            let mut s = state.lock().unwrap();
            s.node("app", FakeNode::new("application").child("mid"));
            s.node("mid", FakeNode::new("panel").child("leaf"));
            s.node("leaf", FakeNode::new("label"));
            s.app(FakeApp {
                token: "app".into(),
                app_pid: Some(8),
                name: Some("DepthApp".into()),
                accessible_id: None,
                process_generation: Some(1),
            });
        }
        let mut service = service_with_state(state);
        let tree = service
            .read_tree(
                &RootSelector::by_pid(8),
                &TreeLimits {
                    max_depth: 1,
                    ..TreeLimits::default()
                },
            )
            .unwrap();
        assert_eq!(tree.roots[0].children.len(), 1);
        let mid = &tree.roots[0].children[0];
        assert!(mid.truncated);
        assert!(mid.children.is_empty());
        assert_eq!(mid.children_count, Some(1));
        assert!(tree.truncated);
        assert_eq!(tree.frontier_remaining, 1);
        assert!(!tree.is_complete());
    }

    #[test]
    fn protected_nodes_are_redacted_skipped_and_refuse_mutation_and_readback() {
        let state = Arc::new(Mutex::new(FakeState::default()));
        {
            let mut s = state.lock().unwrap();
            s.node("app", FakeNode::new("application").child("normal").child("secret"));
            let mut normal = FakeNode::new("push button").named("OK");
            normal
                .actions
                .push(RawAction { index: 0, name: "click".into() });
            s.node("normal", normal);
            let mut secret = FakeNode::new("password text")
                .named("hunter2")
                .protected()
                .editable("hunter2")
                .action(0, "click")
                .child("hidden");
            secret.interfaces.component = true;
            secret.states.focusable = Some(true);
            secret.value = 1234.0;
            s.node("secret", secret);
            s.node("hidden", FakeNode::new("label").named("Hidden"));
            s.app(FakeApp {
                token: "app".into(),
                app_pid: Some(9),
                name: Some("SecretApp".into()),
                accessible_id: None,
                process_generation: Some(1),
            });
        }
        let mut service = service_with_state(state.clone());
        let tree = service
            .read_tree(&RootSelector::by_pid(9), &TreeLimits::default())
            .unwrap();
        assert_eq!(tree.roots[0].children.len(), 2);
        let secret = tree.roots[0]
            .children
            .iter()
            .find(|el| el.protected)
            .expect("protected node");
        assert_eq!(secret.role, "password text");
        assert_eq!(secret.label, None);
        assert_eq!(secret.actions, Some(Vec::<String>::new()));
        assert!(secret.truncated);
        assert!(secret.children.is_empty());
        assert_eq!(tree.protected_count, 1);
        assert_eq!(tree.frontier_remaining, 1);
        assert!(tree.truncated);
        let calls = state.lock().unwrap().calls.clone();
        assert!(!calls.iter().any(|c| c.starts_with("get_children:secret")));
        assert!(!calls.iter().any(|c| c.starts_with("read_text:secret")));
        assert!(!calls.iter().any(|c| c.starts_with("read_value:secret")));
        assert!(!calls.iter().any(|c| c.starts_with("do_action:secret")));

        assert!(matches!(
            service.create_look(
                "secret",
                LookAction::Semantic {
                    semantic: SemanticAction::Press
                }
            ),
            Err(AtspiError::Protected(_))
        ));
        assert!(matches!(
            service.create_look("secret", LookAction::Focus),
            Err(AtspiError::Protected(_))
        ));
        assert!(matches!(
            service.create_look("secret", LookAction::SetText { value: "x".into() }),
            Err(AtspiError::Protected(_))
        ));
        assert!(matches!(
            service.create_look("secret", LookAction::SetValue { value: 1.0 }),
            Err(AtspiError::Protected(_))
        ));
        assert!(matches!(
            service.look_for_ax_action("secret", &AxAction::Press),
            Err(AtspiError::Protected(_))
        ));
        assert!(service.look_count() == 0);

        assert_eq!(
            service.readback_text("secret", 100),
            ReadbackValue::Unreadable {
                reason: "protected control: text is not readable".into()
            }
        );
        assert!(matches!(service.readback_value("secret"), ReadbackValue::Unreadable { .. }));
        assert!(matches!(service.readback_node("secret"), ReadbackValue::Unreadable { .. }));
        let diag = service.diagnostics();
        assert_eq!(diag.protected_count, 1);
        assert!(diag.truncated);
        assert!(diag.frontier_remaining >= 1);
        let calls = state.lock().unwrap().calls.clone();
        assert!(!calls.iter().any(|c| c.starts_with("read_text:secret")));
        assert!(!calls.iter().any(|c| c.starts_with("read_value:secret")));
    }

    #[test]
    fn looks_are_capability_bound_immutable_and_evict_the_oldest() {
        let state = Arc::new(Mutex::new(FakeState::default()));
        {
            let mut s = state.lock().unwrap();
            let mut app = FakeNode::new("application");
            for idx in 0..9 {
                let token = format!("b{idx}");
                app.children.push(token.clone());
                let mut node = FakeNode::new("push button")
                    .named(&format!("Button {idx}"))
                    .action(7, "click");
                if idx == 8 {
                    node.noop = true;
                }
                s.node(&token, node);
            }
            s.node("app", app);
            s.app(FakeApp {
                token: "app".into(),
                app_pid: Some(11),
                name: Some("Looks".into()),
                accessible_id: None,
                process_generation: Some(1),
            });
        }
        let mut service = service_with_state(state.clone());
        service
            .read_tree(
                &RootSelector::by_pid(11),
                &TreeLimits {
                    max_nodes: 64,
                    ..TreeLimits::default()
                },
            )
            .unwrap();

        let mut ids = Vec::new();
        for idx in 0..9 {
            let token = format!("b{idx}");
            let look = service
                .create_look(
                    &token,
                    LookAction::Semantic {
                        semantic: SemanticAction::Press,
                    },
                )
                .unwrap();
            assert_eq!(look.generation, service.generation());
            assert_eq!(look.worker_slot, service.worker_slot());
            assert_eq!(look.element_token, token);
            assert_eq!(
                look.native_action,
                Some(NativeActionBinding { index: 7, name: "click".into() })
            );
            ids.push(look.id);
        }
        assert_eq!(service.look_count(), MAX_LOOKS);
        assert!(service.look(ids[0]).is_none());
        assert!(service.look(ids[1]).is_some());
        assert_eq!(service.diagnostics().looks, MAX_LOOKS);
        assert_eq!(service.diagnostics().max_looks, MAX_LOOKS);
        assert!(state.lock().unwrap().released.contains(&"b0".to_string()));

        let report = service.release_look(ids[1]);
        assert_eq!(report.released_looks, 1);
        assert_eq!(report.released_tokens, 1);
        assert!(report.errors.is_empty());
        assert!(service.look(ids[1]).is_none());
        assert!(state.lock().unwrap().released.contains(&"b1".to_string()));
        let again = service.release_look(ids[1]);
        assert_eq!(again.released_looks, 0);
        assert_eq!(again.released_tokens, 0);

        // The look is single-use: consuming it makes a replay stale.
        let last = *ids.last().unwrap();
        let report = service.perform_look(last).unwrap();
        assert_eq!(report.effect, ActionEffect::Unverifiable);
        assert!(report.success);
        assert!(report.accepted);
        assert!(!report.verified);
        assert_eq!(report.delivery, DeliveryDisposition::DeliveredUnverified);
        assert_eq!(report.retry, RetryDisposition::Unsafe);
        assert!(matches!(service.perform_look(last), Err(AtspiError::StaleLook(_))));
        assert_eq!(
            state
                .lock()
                .unwrap()
                .calls
                .iter()
                .filter(|c| c.starts_with("do_action:b8:7:click"))
                .count(),
            1
        );
        let evidence = report.evidence();
        assert_eq!(evidence.rung, Rung::AxAction);
        assert_eq!(evidence.effect, ActionEffect::Unverifiable);
        assert_eq!(evidence.delivery, DeliveryDisposition::DeliveredUnverified);
        assert_eq!(evidence.retry, RetryDisposition::Unsafe);
    }

    #[test]
    fn shared_token_is_not_released_while_another_look_uses_it() {
        let state = Arc::new(Mutex::new(FakeState::default()));
        {
            let mut s = state.lock().unwrap();
            let mut app = FakeNode::new("application");
            for idx in 0..8 {
                let token = format!("b{idx}");
                app.children.push(token.clone());
                s.node(&token, FakeNode::new("push button").action(0, "press"));
            }
            s.node("app", app);
            s.app(FakeApp {
                token: "app".into(),
                app_pid: Some(12),
                name: Some("Shared".into()),
                accessible_id: None,
                process_generation: Some(1),
            });
        }
        let mut service = service_with_state(state.clone());
        service
            .read_tree(&RootSelector::by_pid(12), &TreeLimits::default())
            .unwrap();
        let press = LookAction::Semantic {
            semantic: SemanticAction::Press,
        };
        let first = service.create_look("b0", press.clone()).unwrap();
        let second = service.create_look("b0", press.clone()).unwrap();
        for idx in 1..7 {
            service
                .create_look(&format!("b{idx}"), press.clone())
                .unwrap();
        }
        assert_eq!(service.look_count(), MAX_LOOKS);
        // Ninth look evicts `first`, but `second` still holds b0.
        let _ninth = service.create_look("b7", press).unwrap();
        assert!(service.look(first.id).is_none());
        assert!(service.look(second.id).is_some());
        assert!(!state.lock().unwrap().released.contains(&"b0".to_string()));
        let report = service.release_look(second.id);
        assert_eq!(report.released_looks, 1);
        assert_eq!(report.released_tokens, 1);
        assert!(state.lock().unwrap().released.contains(&"b0".to_string()));
    }

    #[test]
    fn cleanup_succeeds_locally_even_when_release_or_session_fails() {
        let state = Arc::new(Mutex::new(FakeState::default()));
        {
            let mut s = state.lock().unwrap();
            s.node("app", FakeNode::new("application").child("btn").child("other"));
            s.node("btn", FakeNode::new("push button").action(0, "click"));
            s.node("other", FakeNode::new("push button").action(0, "click"));
            s.app(FakeApp {
                token: "app".into(),
                app_pid: Some(13),
                name: Some("Cleanup".into()),
                accessible_id: None,
                process_generation: Some(1),
            });
        }
        let mut service = service_with_state(state.clone());
        service
            .read_tree(&RootSelector::by_pid(13), &TreeLimits::default())
            .unwrap();
        let press = LookAction::Semantic {
            semantic: SemanticAction::Press,
        };
        let look = service.create_look("btn", press.clone()).unwrap();
        state.lock().unwrap().fail_release = true;
        let report = service.release_look(look.id);
        assert_eq!(report.released_looks, 1);
        assert_eq!(report.released_tokens, 0);
        assert!(!report.errors.is_empty());
        assert!(report.errors[0].contains("release failed"));
        assert!(service.look(look.id).is_none());

        state.lock().unwrap().fail_release = false;
        let a = service.create_look("btn", press.clone()).unwrap();
        let b = service.create_look("other", press).unwrap();
        let cleanup = service.release_all_looks();
        assert_eq!(cleanup.released_looks, 2);
        assert_eq!(service.look_count(), 0);
        if cleanup.errors.is_empty() {
            assert_eq!(cleanup.released_tokens, 2);
        }
        service.release_look(a.id);
        service.release_look(b.id);

        // Session loss drops provider state; cleanup remains a local no-op
        // and new semantic work fails closed.
        let _fresh = service.create_look(
            "btn",
            LookAction::Semantic {
                semantic: SemanticAction::Press,
            },
        );
        let old_generation = service.generation();
        let readiness = service.note_bus_change("unix:path=/run/user/1000/bus2");
        assert!(!readiness.ready);
        assert!(service.generation() > old_generation);
        assert_eq!(service.look_count(), 0);
        assert!(service.diagnostics().generation > old_generation);

        let after = service.release_all_looks();
        assert_eq!(after.released_looks, 0);
        assert!(after.errors.is_empty());
        let stale = service.create_look(
            "btn",
            LookAction::Semantic {
                semantic: SemanticAction::Press,
            },
        );
        assert!(matches!(stale, Err(AtspiError::NotReady(_)) | Err(AtspiError::StaleLook(_))));
    }

    #[test]
    fn capability_look_creation_rejects_unsupported_and_ambiguous_actions() {
        let state = Arc::new(Mutex::new(FakeState::default()));
        {
            let mut s = state.lock().unwrap();
            s.node(
                "app",
                FakeNode::new("application")
                    .child("plain")
                    .child("field")
                    .child("number")
                    .child("readonly")
                    .child("ambig")
                    .child("invoker")
                    .child("both"),
            );
            s.node("plain", FakeNode::new("panel"));
            let mut field = FakeNode::new("text field").editable("abc");
            field.states.focusable = Some(true);
            s.node("field", field);
            s.node("number", FakeNode::new("spin button").value(5.0));
            let mut ro = FakeNode::new("text").editable("fixed").value(3.0);
            ro.states.read_only = Some(true);
            s.node("readonly", ro);
            let mut ambig = FakeNode::new("button");
            ambig
                .actions
                .push(RawAction { index: 0, name: "click".into() });
            ambig
                .actions
                .push(RawAction { index: 1, name: "press".into() });
            s.node("ambig", ambig);
            let mut invoker = FakeNode::new("link");
            invoker.actions.push(RawAction {
                index: 5,
                name: "invoke".into(),
            });
            s.node("invoker", invoker);
            let mut both = FakeNode::new("button");
            both.actions.push(RawAction {
                index: 2,
                name: "activate".into(),
            });
            both.actions
                .push(RawAction { index: 4, name: "click".into() });
            s.node("both", both);
            s.app(FakeApp {
                token: "app".into(),
                app_pid: Some(14),
                name: Some("Actions".into()),
                accessible_id: None,
                process_generation: Some(1),
            });
        }
        let mut service = service_with_state(state);
        let tree = service
            .read_tree(&RootSelector::by_pid(14), &TreeLimits::default())
            .unwrap();
        assert_eq!(tree.roots[0].children.len(), 7);
        let actions_of = |token: &str| -> Vec<String> {
            tree.roots[0]
                .children
                .iter()
                .find(|el| el.id.ends_with(&format!(":{token}")))
                .and_then(|el| el.actions.clone())
                .unwrap_or_default()
        };
        assert!(actions_of("plain").is_empty());
        assert!(actions_of("ambig").is_empty());
        assert_eq!(actions_of("invoker"), vec!["invoke".to_string()]);
        let mut both_actions = actions_of("both");
        both_actions.sort();
        assert_eq!(both_actions, vec!["invoke".to_string(), "press".to_string()]);
        let field_actions = actions_of("field");
        assert!(field_actions.contains(&"set_text".to_string()));
        assert!(!field_actions.contains(&"grab-focus".to_string()));
        let number_actions = actions_of("number");
        assert!(number_actions.contains(&"set-value".to_string()));
        assert!(!actions_of("readonly").contains(&"set_text".to_string()));
        assert!(!actions_of("readonly").contains(&"set-value".to_string()));

        assert!(matches!(
            service.create_look("plain", LookAction::Focus),
            Err(AtspiError::UnsupportedAction(_))
        ));
        assert!(matches!(
            service.create_look("plain", LookAction::SetText { value: "x".into() }),
            Err(AtspiError::UnsupportedAction(_))
        ));
        assert!(matches!(
            service.create_look("plain", LookAction::SetValue { value: 1.0 }),
            Err(AtspiError::UnsupportedAction(_))
        ));
        assert!(matches!(
            service.create_look(
                "plain",
                LookAction::Semantic {
                    semantic: SemanticAction::Press
                }
            ),
            Err(AtspiError::UnsupportedAction(_))
        ));
        assert!(matches!(
            service.create_look(
                "ambig",
                LookAction::Semantic {
                    semantic: SemanticAction::Press
                }
            ),
            Err(AtspiError::AmbiguousAction(_))
        ));
        assert!(matches!(
            service.look_for_ax_action("ambig", &AxAction::Press),
            Err(AtspiError::AmbiguousAction(_))
        ));
        assert!(matches!(
            service.look_for_ax_action("plain", &AxAction::Press),
            Err(AtspiError::UnsupportedAction(_))
        ));
        let invoker_look = service
            .look_for_ax_action("invoker", &AxAction::Press)
            .unwrap();
        assert_eq!(
            invoker_look.native_action,
            Some(NativeActionBinding {
                index: 5,
                name: "invoke".into()
            })
        );
        let press_look = service
            .look_for_ax_action("both", &AxAction::Press)
            .unwrap();
        assert_eq!(press_look.native_action.as_ref().unwrap().index, 4);
        assert_eq!(press_look.native_action.as_ref().unwrap().name, "click");
        assert!(matches!(
            service.create_look("readonly", LookAction::SetValue { value: 1.0 }),
            Err(AtspiError::UnsupportedAction(_))
        ));
        assert!(matches!(
            service.create_look("readonly", LookAction::SetText { value: "x".into() }),
            Err(AtspiError::UnsupportedAction(_))
        ));
        assert!(matches!(
            service.look_for_ax_action("readonly", &AxAction::SetValue { value: "7".into() }),
            Err(AtspiError::UnsupportedAction(_))
        ));
        let field_value = service
            .look_for_ax_action("field", &AxAction::SetValue { value: "9".into() })
            .unwrap();
        assert!(matches!(field_value.action, LookAction::SetText { ref value } if value == "9"));
        let number_value = service
            .look_for_ax_action("number", &AxAction::SetValue { value: "9".into() })
            .unwrap();
        assert_eq!(number_value.action, LookAction::SetValue { value: 9.0 });
        assert!(matches!(
            service.look_for_ax_action("number", &AxAction::SetValue { value: "NaN".into() }),
            Err(AtspiError::UnsupportedAction(_))
        ));
    }

    #[test]
    fn press_confirmed_by_state_change_and_unverified_when_no_change() {
        let state = Arc::new(Mutex::new(FakeState::default()));
        {
            let mut s = state.lock().unwrap();
            s.node("app", FakeNode::new("application").child("btn").child("noop"));
            let mut btn = FakeNode::new("push button").action(0, "click");
            btn.states.checked = Some(false);
            s.node("btn", btn);
            let mut noop = FakeNode::new("push button").action(0, "click");
            noop.states.checked = Some(false);
            noop.noop = true;
            s.node("noop", noop);
            s.app(FakeApp {
                token: "app".into(),
                app_pid: Some(15),
                name: Some("Mut".into()),
                accessible_id: None,
                process_generation: Some(1),
            });
        }
        let mut service = service_with_state(state.clone());
        service
            .read_tree(&RootSelector::by_pid(15), &TreeLimits::default())
            .unwrap();
        let look = service
            .create_look(
                "btn",
                LookAction::Semantic {
                    semantic: SemanticAction::Press,
                },
            )
            .unwrap();
        let report = service.perform_look(look.id).unwrap();
        assert!(report.success);
        assert!(report.accepted);
        assert!(report.verified);
        assert_eq!(report.effect, ActionEffect::Confirmed);
        assert_eq!(report.delivery, DeliveryDisposition::DeliveredVerified);
        assert_eq!(report.retry, RetryDisposition::Unsafe);
        assert_eq!(report.look_id, Some(look.id));
        assert_eq!(report.backend, BACKEND_ATSPI_NATIVE);
        assert_eq!(report.generation, service.generation());
        assert!(matches!(report.readback, Some(ReadbackValue::Node { .. })));
        assert_eq!(
            state
                .lock()
                .unwrap()
                .calls
                .iter()
                .filter(|c| c.starts_with("do_action:btn:0:click"))
                .count(),
            1
        );

        let noop_look = service
            .create_look(
                "noop",
                LookAction::Semantic {
                    semantic: SemanticAction::Press,
                },
            )
            .unwrap();
        let report = service.perform_look(noop_look.id).unwrap();
        assert!(report.success);
        assert!(report.accepted);
        assert!(!report.verified);
        assert_eq!(report.effect, ActionEffect::Unverifiable);
        assert_eq!(report.delivery, DeliveryDisposition::DeliveredUnverified);
        assert_eq!(report.retry, RetryDisposition::Unsafe);
        let evidence = report.evidence();
        assert_eq!(evidence.effect, ActionEffect::Unverifiable);
        assert_eq!(evidence.delivery, DeliveryDisposition::DeliveredUnverified);
    }

    #[test]
    fn focus_is_confirmed_or_suspected_noop_from_readback() {
        let state = Arc::new(Mutex::new(FakeState::default()));
        {
            let mut s = state.lock().unwrap();
            s.node("app", FakeNode::new("application").child("field").child("stuck"));
            let mut field = FakeNode::new("text field").component(true);
            field.states.focused = Some(false);
            s.node("field", field);
            let mut stuck = FakeNode::new("text field").component(true);
            stuck.states.focused = Some(false);
            stuck.noop = true;
            s.node("stuck", stuck);
            s.app(FakeApp {
                token: "app".into(),
                app_pid: Some(16),
                name: Some("Focus".into()),
                accessible_id: None,
                process_generation: Some(1),
            });
        }
        let mut service = service_with_state(state);
        service
            .read_tree(&RootSelector::by_pid(16), &TreeLimits::default())
            .unwrap();
        let look = service.create_look("field", LookAction::Focus).unwrap();
        assert!(look.native_action.is_none());
        let report = service.perform_look(look.id).unwrap();
        assert!(report.success);
        assert!(report.verified);
        assert_eq!(report.effect, ActionEffect::Confirmed);
        assert_eq!(report.delivery, DeliveryDisposition::DeliveredVerified);

        let stuck = service.create_look("stuck", LookAction::Focus).unwrap();
        let report = service.perform_look(stuck.id).unwrap();
        assert!(!report.success);
        assert!(report.accepted);
        assert!(!report.verified);
        assert_eq!(report.effect, ActionEffect::SuspectedNoop);
        assert_eq!(report.delivery, DeliveryDisposition::DeliveredUnverified);
        assert_eq!(report.retry, RetryDisposition::Unsafe);
        assert!(report.recovery.is_some());
    }

    #[test]
    fn set_text_readback_distinguishes_confirmed_partial_and_failure() {
        let state = Arc::new(Mutex::new(FakeState::default()));
        {
            let mut s = state.lock().unwrap();
            s.node(
                "app",
                FakeNode::new("application")
                    .child("edit")
                    .child("stuck")
                    .child("unreadable"),
            );
            s.node("edit", FakeNode::new("text field").editable("old"));
            let mut stuck = FakeNode::new("text field").editable("old");
            stuck.noop = true;
            s.node("stuck", stuck);
            s.node("unreadable", FakeNode::new("text field").editable("old"));
            s.app(FakeApp {
                token: "app".into(),
                app_pid: Some(17),
                name: Some("Text".into()),
                accessible_id: None,
                process_generation: Some(1),
            });
        }
        let mut service = service_with_state(state.clone());
        service
            .read_tree(&RootSelector::by_pid(17), &TreeLimits::default())
            .unwrap();

        let look = service
            .create_look("edit", LookAction::SetText { value: "new value".into() })
            .unwrap();
        let report = service.perform_look(look.id).unwrap();
        assert!(report.success);
        assert!(report.verified);
        assert_eq!(report.effect, ActionEffect::Confirmed);
        assert_eq!(report.delivery, DeliveryDisposition::DeliveredVerified);
        assert_eq!(
            report.readback,
            Some(ReadbackValue::Text {
                text: "new value".into(),
                truncated: false
            })
        );
        assert!(state
            .lock()
            .unwrap()
            .calls
            .iter()
            .any(|c| c == "set_text:edit:new value"));

        let look = service
            .create_look("stuck", LookAction::SetText { value: "new value".into() })
            .unwrap();
        let report = service.perform_look(look.id).unwrap();
        assert!(!report.success);
        assert!(report.accepted);
        assert!(!report.verified);
        assert_eq!(report.effect, ActionEffect::Partial);
        assert_eq!(report.delivery, DeliveryDisposition::DeliveredUnverified);
        assert_eq!(report.retry, RetryDisposition::Unsafe);
        assert_eq!(
            report.readback,
            Some(ReadbackValue::Text {
                text: "old".into(),
                truncated: false
            })
        );
        assert!(report.recovery.is_some());

        state.lock().unwrap().fail_read_text = true;
        let look = service
            .create_look("unreadable", LookAction::SetText { value: "new value".into() })
            .unwrap();
        let report = service.perform_look(look.id).unwrap();
        assert!(report.success);
        assert!(report.accepted);
        assert!(!report.verified);
        assert_eq!(report.effect, ActionEffect::Unverifiable);
        assert_eq!(report.delivery, DeliveryDisposition::DeliveredUnverified);
        assert!(matches!(report.readback, Some(ReadbackValue::Unreadable { .. })));
        assert!(report.readback_error.is_some());
        assert!(state
            .lock()
            .unwrap()
            .calls
            .iter()
            .any(|c| c.starts_with("set_text:unreadable")));
    }

    #[test]
    fn set_value_compares_numeric_readback_and_handles_failure() {
        let state = Arc::new(Mutex::new(FakeState::default()));
        {
            let mut s = state.lock().unwrap();
            s.node(
                "app",
                FakeNode::new("application")
                    .child("spin")
                    .child("stuck")
                    .child("unreadable"),
            );
            s.node("spin", FakeNode::new("spin button").value(1.0));
            let mut stuck = FakeNode::new("spin button").value(1.0);
            stuck.noop = true;
            s.node("stuck", stuck);
            s.node("unreadable", FakeNode::new("spin button").value(1.0));
            s.app(FakeApp {
                token: "app".into(),
                app_pid: Some(18),
                name: Some("Values".into()),
                accessible_id: None,
                process_generation: Some(1),
            });
        }
        let mut service = service_with_state(state.clone());
        service
            .read_tree(&RootSelector::by_pid(18), &TreeLimits::default())
            .unwrap();
        let look = service
            .create_look("spin", LookAction::SetValue { value: 42.5 })
            .unwrap();
        let report = service.perform_look(look.id).unwrap();
        assert!(report.success);
        assert!(report.verified);
        assert_eq!(report.effect, ActionEffect::Confirmed);
        assert_eq!(report.readback, Some(ReadbackValue::Value { value: 42.5, read_only: false }));
        let look = service
            .create_look("stuck", LookAction::SetValue { value: 42.5 })
            .unwrap();
        let report = service.perform_look(look.id).unwrap();
        assert!(!report.success);
        assert!(report.accepted);
        assert_eq!(report.effect, ActionEffect::Partial);
        assert_eq!(report.delivery, DeliveryDisposition::DeliveredUnverified);
        assert!(matches!(
            report.readback,
            Some(ReadbackValue::Value { value, .. }) if value == 1.0
        ));

        state.lock().unwrap().fail_read_value = true;
        let look = service
            .create_look("unreadable", LookAction::SetValue { value: 9.0 })
            .unwrap();
        let report = service.perform_look(look.id).unwrap();
        assert!(report.success);
        assert!(report.accepted);
        assert_eq!(report.effect, ActionEffect::Unverifiable);
        assert_eq!(report.delivery, DeliveryDisposition::DeliveredUnverified);
        assert!(matches!(report.readback, Some(ReadbackValue::Unreadable { .. })));
        assert!(report.readback_error.is_some());
    }

    #[test]
    fn provider_refusal_unverified_and_uncertain_mutations_are_distinct() {
        let state = Arc::new(Mutex::new(FakeState::default()));
        {
            let mut s = state.lock().unwrap();
            s.node("app", FakeNode::new("application").child("btn"));
            s.node(
                "btn",
                FakeNode::new("push button")
                    .action(2, "click")
                    .editable("x"),
            );
            s.app(FakeApp {
                token: "app".into(),
                app_pid: Some(19),
                name: Some("Delivery".into()),
                accessible_id: None,
                process_generation: Some(1),
            });
        }
        let mut service = service_with_state(state.clone());
        service
            .read_tree(&RootSelector::by_pid(19), &TreeLimits::default())
            .unwrap();
        let press = LookAction::Semantic {
            semantic: SemanticAction::Press,
        };

        state.lock().unwrap().mutation_mode = MutationMode::Decline;
        let look = service.create_look("btn", press.clone()).unwrap();
        let report = service.perform_look(look.id).unwrap();
        assert!(!report.success);
        assert!(!report.accepted);
        assert!(!report.verified);
        assert_eq!(report.effect, ActionEffect::Refused);
        assert_eq!(report.delivery, DeliveryDisposition::NotDelivered);
        assert_eq!(report.retry, RetryDisposition::Safe);
        assert!(report.recovery.is_some());
        assert_eq!(report.evidence().retry, RetryDisposition::Safe);

        state.lock().unwrap().mutation_mode = MutationMode::Error {
            started: Some(false),
            returned: Some(false),
            message: "pre-validation failed".into(),
        };
        let look = service.create_look("btn", press.clone()).unwrap();
        let report = service.perform_look(look.id).unwrap();
        assert!(!report.success);
        assert_eq!(report.effect, ActionEffect::Refused);
        assert_eq!(report.delivery, DeliveryDisposition::NotDelivered);
        assert_eq!(report.retry, RetryDisposition::Safe);
        assert!(report.recovery.is_some());

        state.lock().unwrap().mutation_mode = MutationMode::StartedNotReturned;
        let look = service.create_look("btn", press.clone()).unwrap();
        let report = service.perform_look(look.id).unwrap();
        assert!(!report.success);
        assert_eq!(report.effect, ActionEffect::Unverifiable);
        assert_eq!(report.delivery, DeliveryDisposition::DeliveryUncertain);
        assert_eq!(report.retry, RetryDisposition::Unsafe);
        assert!(report.recovery.is_some());

        state.lock().unwrap().mutation_mode = MutationMode::Error {
            started: Some(true),
            returned: Some(false),
            message: "started then failed".into(),
        };
        let calls_before = state
            .lock()
            .unwrap()
            .calls
            .iter()
            .filter(|c| c.starts_with("do_action:btn:2:click"))
            .count();
        let look = service.create_look("btn", press.clone()).unwrap();
        let report = service.perform_look(look.id).unwrap();
        let calls_after = state
            .lock()
            .unwrap()
            .calls
            .iter()
            .filter(|c| c.starts_with("do_action:btn:2:click"))
            .count();
        assert_eq!(calls_after, calls_before + 1, "must not auto-retry");
        assert!(!report.success);
        assert_eq!(report.effect, ActionEffect::Unverifiable);
        assert_eq!(report.delivery, DeliveryDisposition::DeliveryUncertain);
        assert_eq!(report.retry, RetryDisposition::Unsafe);
        assert!(report.recovery.is_some());
        assert!(service.look(look.id).is_none());

        // Timeout after dispatch is uncertain, not refused, and invalidates
        // the worker generation and every look.
        let timeout_state = Arc::new(Mutex::new(FakeState::default()));
        {
            let mut s = timeout_state.lock().unwrap();
            s.node("app", FakeNode::new("application").child("btn"));
            s.node("btn", FakeNode::new("push button").action(0, "click"));
            s.app(FakeApp {
                token: "app".into(),
                app_pid: Some(20),
                name: Some("Timed".into()),
                accessible_id: None,
                process_generation: Some(1),
            });
        }
        let mut service = service_with_state(timeout_state.clone());
        service
            .read_tree(&RootSelector::by_pid(20), &TreeLimits::default())
            .unwrap();
        let look = service.create_look("btn", press).unwrap();
        let old_generation = service.generation();
        timeout_state.lock().unwrap().mutation_mode = MutationMode::Timeout;
        let report = service.perform_look(look.id).unwrap();
        assert!(!report.success);
        assert_eq!(report.effect, ActionEffect::Unverifiable);
        assert_eq!(report.delivery, DeliveryDisposition::DeliveryUncertain);
        assert_eq!(report.retry, RetryDisposition::Unsafe);
        assert!(report.recovery.is_some());
        assert!(service.generation() > old_generation);
        assert!(!service.is_ready());
        assert_eq!(service.look_count(), 0);
        assert!(matches!(service.perform_look(look.id), Err(AtspiError::StaleLook(_))));
    }

    #[test]
    fn semantic_actions_only_use_atspi_worker_ops() {
        let state = demo_state();
        let mut service = service_with_state(state.clone());
        service
            .read_tree(&RootSelector::by_pid(4242), &TreeLimits::default())
            .unwrap();
        let look = service.look_for_ax_action("btn", &AxAction::Press).unwrap();
        let report = service.perform_look(look.id).unwrap();
        assert_eq!(report.effect, ActionEffect::Confirmed);
        let calls = state.lock().unwrap().calls.clone();
        assert!(calls.iter().any(|c| c == "do_action:btn:3:click"));
        for call in &calls {
            let op = call.split(':').next().unwrap();
            assert!(
                matches!(
                    op,
                    "resolve_app"
                        | "get_node"
                        | "get_children"
                        | "do_action"
                        | "set_text"
                        | "set_value"
                        | "grab_focus"
                        | "read_text"
                        | "read_value"
                        | "release"
                ),
                "unexpected non-AT-SPI operation {call}"
            );
        }
    }
}
