//! Native Windows UI Automation look model, pattern authority and client.
//!
//! The pure half lives here and is unit-tested on every host with a fake
//! [`UiaBackend`]:
//!
//! - **Scoped looks** — [`LookTarget`] binds a read to one exact PID, HWND and
//!   process generation. [`build_look_tree`] rejects anything else and walks
//!   the returned tree breadth-first under hard depth/node/child limits.
//! - **Immutable native looks** — [`LookStore`] keeps at most 8 looks in LRU
//!   order. Every look is immutable; tokens are opaque (`uat_…`) and map back
//!   only inside the store. A worker restart or generation change invalidates
//!   every look and token.
//! - **Pattern authority** — semantic actions require the element to declare
//!   the corresponding UIA pattern (`Invoke`, `Toggle`, `SelectionItem`,
//!   `ExpandCollapse`, `Value`, `RangeValue`, `Scroll`, `Focus`). There is no
//!   coordinate or input fallback here: unsupported means refused.
//! - **Read-only reads** — value/range/toggle/selection/expand/focus reads
//!   only issue the getter call; they never invoke a setter.
//! - **Sensitive targets** — password and protected elements are redacted at
//!   sanitisation time (value dropped, public actions emptied) and every
//!   semantic get/set/action is refused fail-closed.
//! - **Focus** — requires a fresh `enabled == Known(true)` and
//!   `keyboard_focusable == Some(true)`; unknown is refused.
//! - **Readback** — after a provider accepts an action, a failed verification
//!   read is reported as `Readback::Failed` while `accepted` stays `true`.
//!   Scroll reports the number of completed provider steps even on failure.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::platform_windows::root::WindowIdentity;
use crate::types::{Rect, Tri, UiElement};

/// Maximum native looks retained (LRU).
pub const MAX_NATIVE_LOOKS: usize = 8;

/// Hard child cap per node during a bounded walk.
pub const MAX_CHILDREN_PER_NODE: usize = 10_000;
/// Hard node cap for one look.
pub const MAX_NODES_PER_LOOK: usize = 10_000;
/// Hard depth cap for one look.
pub const MAX_LOOK_DEPTH: usize = 32;

/// The window/process scope a native look is allowed to read.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct LookTarget {
    pub identity: WindowIdentity,
    pub window_token: Option<String>,
    pub app_name: Option<String>,
}

impl LookTarget {
    pub fn new(identity: WindowIdentity) -> Self {
        Self {
            identity,
            window_token: None,
            app_name: None,
        }
    }

    pub fn with_window_token(mut self, token: impl Into<String>) -> Self {
        self.window_token = Some(token.into());
        self
    }

    pub fn with_app_name(mut self, name: impl Into<String>) -> Self {
        self.app_name = Some(name.into());
        self
    }
}

/// Limits applied to one bounded look.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TreeLimits {
    pub max_depth: usize,
    pub max_nodes: usize,
    pub max_children: usize,
}

impl Default for TreeLimits {
    fn default() -> Self {
        Self {
            max_depth: MAX_LOOK_DEPTH,
            max_nodes: MAX_NODES_PER_LOOK,
            max_children: MAX_CHILDREN_PER_NODE,
        }
    }
}

impl TreeLimits {
    pub fn clamped(self) -> Self {
        Self {
            max_depth: self.max_depth.min(MAX_LOOK_DEPTH),
            max_nodes: self.max_nodes.clamp(1, MAX_NODES_PER_LOOK),
            max_children: self.max_children.clamp(0, MAX_CHILDREN_PER_NODE),
        }
    }
}

/// Supported UIA pattern authority classes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiaPatternKind {
    Invoke,
    Toggle,
    SelectionItem,
    ExpandCollapse,
    Value,
    RangeValue,
    Scroll,
    Focus,
}

impl UiaPatternKind {
    pub const ALL: [UiaPatternKind; 8] = [
        Self::Invoke,
        Self::Toggle,
        Self::SelectionItem,
        Self::ExpandCollapse,
        Self::Value,
        Self::RangeValue,
        Self::Scroll,
        Self::Focus,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Invoke => "invoke",
            Self::Toggle => "toggle",
            Self::SelectionItem => "selection_item",
            Self::ExpandCollapse => "expand_collapse",
            Self::Value => "value",
            Self::RangeValue => "range_value",
            Self::Scroll => "scroll",
            Self::Focus => "focus",
        }
    }

    /// The public UIA name (matching `AxAction::declared_names`).
    pub fn declared_name(self) -> &'static str {
        match self {
            Self::Invoke => "Invoke",
            Self::Toggle => "Toggle",
            Self::SelectionItem => "SelectionItem",
            Self::ExpandCollapse => "ExpandCollapse",
            Self::Value => "Value",
            Self::RangeValue => "RangeValue",
            Self::Scroll => "Scroll",
            Self::Focus => "Focus",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        match name
            .trim()
            .to_ascii_lowercase()
            .replace([' ', '-', '_'], "")
            .as_str()
        {
            "invoke" => Some(Self::Invoke),
            "toggle" => Some(Self::Toggle),
            "selectionitem" => Some(Self::SelectionItem),
            "expandcollapse" => Some(Self::ExpandCollapse),
            "value" => Some(Self::Value),
            "rangevalue" => Some(Self::RangeValue),
            "scroll" => Some(Self::Scroll),
            "focus" | "setfocus" => Some(Self::Focus),
            _ => None,
        }
    }
}

/// Raw UIA range value information.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct RawRange {
    pub current: f64,
    pub min: f64,
    pub max: f64,
    pub read_only: bool,
}

/// Public range value read.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct UiaRange {
    pub current: f64,
    pub min: f64,
    pub max: f64,
    pub small_change: f64,
    pub large_change: f64,
}

/// A raw node sent by the worker for a look.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RawUiaNode {
    pub pid: u32,
    #[serde(default)]
    pub hwnd: Option<u64>,
    pub process_generation: u64,
    #[serde(default)]
    pub control_type: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub automation_id: Option<String>,
    #[serde(default)]
    pub value: Option<String>,
    #[serde(default)]
    pub bounds: Option<Rect>,
    #[serde(default)]
    pub enabled: Tri,
    #[serde(default)]
    pub focused: bool,
    #[serde(default)]
    pub keyboard_focusable: Option<bool>,
    #[serde(default)]
    pub password: bool,
    #[serde(default)]
    pub protected: bool,
    #[serde(default)]
    pub patterns: Vec<UiaPatternKind>,
    #[serde(default)]
    pub range: Option<RawRange>,
    #[serde(default)]
    pub value_read_only: Option<bool>,
    #[serde(default)]
    pub children: Vec<RawUiaNode>,
    #[serde(default)]
    pub children_count: Option<u32>,
    #[serde(default)]
    pub truncated: bool,
}

impl RawUiaNode {
    pub fn leaf(pid: u32, process_generation: u64, control_type: &str) -> Self {
        Self {
            pid,
            hwnd: None,
            process_generation,
            control_type: control_type.to_string(),
            name: None,
            automation_id: None,
            value: None,
            bounds: None,
            enabled: Tri::Known(true),
            focused: false,
            keyboard_focusable: None,
            password: false,
            protected: false,
            patterns: Vec::new(),
            range: None,
            value_read_only: None,
            children: Vec::new(),
            children_count: None,
            truncated: false,
        }
    }
}

/// Result of a worker tree read.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RawLook {
    /// The worker generation that produced this look.
    pub worker_generation: u64,
    /// Opaque look id minted by the worker. The engine adopts it so the
    /// worker's retained native look and the client's look store agree on
    /// the identifier carried by [`UiaCall`]. Older/scripted backends may
    /// omit it, in which case the engine mints a local id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub look_id: Option<String>,
    pub roots: Vec<RawUiaNode>,
    #[serde(default)]
    pub truncated: bool,
    #[serde(default)]
    pub window_title: Option<String>,
}

/// Internal immutable look node. Values of sensitive nodes are cleared and
/// tokens are assigned only after the bounded walk.
#[derive(Debug, Clone, PartialEq)]
pub struct UiaNode {
    pub token: String,
    pub path: Vec<usize>,
    pub pid: u32,
    pub hwnd: Option<u64>,
    pub process_generation: u64,
    pub control_type: String,
    pub name: Option<String>,
    pub automation_id: Option<String>,
    pub value: Option<String>,
    pub bounds: Option<Rect>,
    pub enabled: Tri,
    pub focused: bool,
    pub keyboard_focusable: Option<bool>,
    pub password: bool,
    pub protected: bool,
    pub patterns: Vec<UiaPatternKind>,
    pub range: Option<RawRange>,
    pub value_read_only: Option<bool>,
    pub children: Vec<UiaNode>,
    pub children_count: Option<u32>,
    pub truncated: bool,
}

impl UiaNode {
    pub fn is_sensitive(&self) -> bool {
        self.password || self.protected
    }

    pub fn supports(&self, pattern: UiaPatternKind) -> bool {
        self.patterns.contains(&pattern)
    }

    fn public_actions(&self) -> Vec<String> {
        if self.is_sensitive() {
            return Vec::new();
        }
        self.patterns
            .iter()
            .map(|p| p.declared_name().to_string())
            .collect()
    }

    fn public_value(&self) -> Option<String> {
        if self.is_sensitive() {
            None
        } else {
            self.value.clone()
        }
    }

    fn to_ui_element(&self) -> UiElement {
        UiElement {
            id: self.token.clone(),
            role: normalize_control_type(&self.control_type),
            label: self.name.clone(),
            value: self.public_value(),
            bounds: self.bounds,
            enabled: self.enabled,
            focused: Tri::Known(self.focused),
            actions: Some(self.public_actions()),
            children: self.children.iter().map(UiaNode::to_ui_element).collect(),
            children_count: self.children_count,
            truncated: self.truncated,
            protected: self.password || self.protected,
        }
    }
}

/// Normalize a UIA control type (`ControlType.Button` or `Button`) to a
/// stable role string.
pub fn normalize_control_type(raw: &str) -> String {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix("ControlType.")
        .or_else(|| trimmed.strip_prefix("controltype."))
        .unwrap_or(trimmed);
    if stripped.is_empty() {
        "Custom".to_string()
    } else {
        stripped.to_string()
    }
}

fn sanitize_node(raw: &RawUiaNode) -> UiaNode {
    let sensitive = raw.password || raw.protected;
    UiaNode {
        token: String::new(),
        path: Vec::new(),
        pid: raw.pid,
        hwnd: raw.hwnd,
        process_generation: raw.process_generation,
        control_type: normalize_control_type(&raw.control_type),
        name: raw.name.clone(),
        automation_id: raw.automation_id.clone(),
        value: if sensitive { None } else { raw.value.clone() },
        bounds: raw.bounds,
        enabled: raw.enabled,
        focused: raw.focused,
        keyboard_focusable: raw.keyboard_focusable,
        password: raw.password,
        protected: raw.protected,
        patterns: raw.patterns.clone(),
        range: raw.range,
        value_read_only: raw.value_read_only,
        children: Vec::new(),
        children_count: raw.children_count,
        truncated: raw.truncated,
    }
}

struct FlatNode {
    /// The bounded walk tracks edges via the parent's child list; the child
    /// vector is filled back in during materialisation.
    children: Vec<usize>,
    node: UiaNode,
}

/// Bounded BFS tree build for one exact live window identity.
fn build_look_tree(
    raw: &RawLook,
    target: &LookTarget,
    limits: TreeLimits,
) -> Result<(Vec<UiaNode>, bool, usize), UiaError> {
    let limits = limits.clamped();
    let identity = &target.identity;
    let Some(root_raw) = raw.roots.iter().find(|node| {
        node.pid == identity.pid
            && node.process_generation == identity.process_generation
            && node.hwnd == Some(identity.hwnd)
    }) else {
        return Err(UiaError::TargetMissing(format!(
            "no root with exact PID {} / HWND 0x{:x} / generation {}",
            identity.pid, identity.hwnd, identity.process_generation
        )));
    };

    let mut flat: Vec<FlatNode> = Vec::new();
    flat.push(FlatNode {
        children: Vec::new(),
        node: sanitize_node(root_raw),
    });
    let mut queue: VecDeque<(usize, &RawUiaNode, usize)> = VecDeque::new();
    queue.push_back((0, root_raw, 0));
    let mut truncated = raw.truncated;

    while let Some((flat_idx, raw_node, depth)) = queue.pop_front() {
        if raw_node.children.is_empty() {
            continue;
        }
        if depth >= limits.max_depth {
            flat[flat_idx].node.truncated = true;
            truncated = true;
            continue;
        }
        if raw_node.children.len() > limits.max_children {
            flat[flat_idx].node.truncated = true;
            truncated = true;
        }
        let mut child_indices = Vec::new();
        for child in raw_node.children.iter().take(limits.max_children) {
            if child.pid != identity.pid || child.process_generation != identity.process_generation
            {
                // Never follow a child that belongs to another process or a
                // recycled HWND/process generation.
                continue;
            }
            if flat.len() >= limits.max_nodes {
                flat[flat_idx].node.truncated = true;
                truncated = true;
                break;
            }
            let child_idx = flat.len();
            flat.push(FlatNode {
                children: Vec::new(),
                node: sanitize_node(child),
            });
            child_indices.push(child_idx);
            queue.push_back((child_idx, child, depth + 1));
        }
        flat[flat_idx].children = child_indices;
    }
    let total = flat.len();

    fn materialize(
        flat: &mut Vec<Option<FlatNode>>,
        index: usize,
        path: &mut Vec<usize>,
    ) -> UiaNode {
        let Some(entry) = flat.get_mut(index).and_then(Option::take) else {
            return sanitize_node(&RawUiaNode::leaf(0, 0, "Custom"));
        };
        let mut node = entry.node;
        let mut children = Vec::with_capacity(entry.children.len());
        for (i, child_idx) in entry.children.iter().enumerate() {
            path.push(i);
            children.push(materialize(flat, *child_idx, path));
            path.pop();
        }
        node.path = path.clone();
        node.children = children;
        node
    }

    let mut flat: Vec<Option<FlatNode>> = flat.into_iter().map(Some).collect();
    let mut path = vec![0usize];
    let root = materialize(&mut flat, 0, &mut path);
    Ok((vec![root], truncated, total))
}

/// A read look returned to callers: the public tree plus its binding.
#[derive(Debug, Clone, PartialEq)]
pub struct LookRead {
    pub look_id: String,
    pub generation: u64,
    pub roots: Vec<UiElement>,
    pub truncated: bool,
    pub element_count: usize,
    pub window_title: Option<String>,
    pub target: LookTarget,
}

impl LookRead {
    pub fn app_name(&self) -> Option<&str> {
        self.target.app_name.as_deref()
    }
}

/// Resolved native token, carrying the immutable node snapshot.
#[derive(Debug, Clone, PartialEq)]
pub struct LookElement {
    pub token: String,
    pub look_id: String,
    pub generation: u64,
    pub target: LookTarget,
    pub path: Vec<usize>,
    pub node: UiaNode,
}

/// Token lookup result for preflight validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenBinding {
    pub token: String,
    pub look_id: String,
    pub generation: u64,
    pub path: Vec<usize>,
}

/// Opaque native look store: immutable looks, max 8 LRU.
#[derive(Debug)]
pub struct LookStore {
    generation: u64,
    max_looks: usize,
    next_look: u64,
    salt: String,
    looks: VecDeque<StoredLook>,
    token_index: HashMap<String, (String, Vec<usize>)>,
    retired_tokens: HashSet<String>,
    retired_looks: HashSet<String>,
}

#[derive(Debug)]
struct StoredLook {
    look_id: String,
    generation: u64,
    target: LookTarget,
    roots: Vec<UiaNode>,
}

impl Default for LookStore {
    fn default() -> Self {
        Self::new()
    }
}

impl LookStore {
    pub fn new() -> Self {
        let salt = format!(
            "{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default(),
            std::ptr::from_ref(&MAX_NATIVE_LOOKS) as usize
        );
        Self::with_salt(salt)
    }

    pub fn with_salt(salt: impl Into<String>) -> Self {
        Self {
            generation: 1,
            max_looks: MAX_NATIVE_LOOKS,
            next_look: 0,
            salt: salt.into(),
            looks: VecDeque::new(),
            token_index: HashMap::new(),
            retired_tokens: HashSet::new(),
            retired_looks: HashSet::new(),
        }
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn len(&self) -> usize {
        self.looks.len()
    }

    pub fn is_empty(&self) -> bool {
        self.looks.is_empty()
    }

    /// Invalidate every look/token and advance the generation (worker restart).
    pub fn invalidate(&mut self) -> u64 {
        self.generation = self.generation.saturating_add(1);
        self.clear_looks();
        self.generation
    }

    /// Invalidate every look/token and align the generation with the worker's
    /// reported generation (moving forward only when the worker is ahead).
    pub fn invalidate_to(&mut self, generation: u64) -> u64 {
        // Align exactly with a worker that already advanced its generation.
        // Forcing an extra +1 here made the runtime and worker chase each
        // other forever after the first invalidation.
        self.generation = self.generation.max(generation.max(1));
        self.clear_looks();
        self.generation
    }

    fn clear_looks(&mut self) {
        for look in self.looks.drain(..) {
            self.retired_looks.insert(look.look_id);
        }
        for token in self.token_index.drain().map(|(token, _)| token) {
            self.retired_tokens.insert(token);
        }
        if self.retired_tokens.len() > 512 {
            self.retired_tokens.clear();
        }
        if self.retired_looks.len() > 128 {
            self.retired_looks.clear();
        }
    }

    fn digest(&self, material: &str) -> String {
        let mut hasher = Sha256::new();
        hasher.update(self.salt.as_bytes());
        hasher.update(b"\0");
        hasher.update(material.as_bytes());
        let digest = hasher.finalize();
        format!("uat_{}", hex::encode(&digest[..12]))
    }

    fn look_token(&mut self, seq: u64) -> String {
        let mut hasher = Sha256::new();
        hasher.update(self.salt.as_bytes());
        hasher.update(b"\0look\0");
        hasher.update(seq.to_be_bytes());
        let digest = hasher.finalize();
        format!("ulook_{}", hex::encode(&digest[..10]))
    }

    fn insert(
        &mut self,
        target: LookTarget,
        raw: &RawLook,
        limits: TreeLimits,
    ) -> Result<LookRead, UiaError> {
        if raw.worker_generation != self.generation {
            return Err(UiaError::WorkerGeneration {
                expected: self.generation,
                actual: raw.worker_generation,
            });
        }
        let (mut roots, walked_truncated, element_count) = build_look_tree(raw, &target, limits)?;
        self.next_look = self.next_look.saturating_add(1);
        let look_id = match raw.look_id.as_deref().map(str::trim) {
            Some(id) if !id.is_empty() => {
                if self.retired_looks.contains(id) {
                    return Err(UiaError::LookEvicted(id.to_string()));
                }
                if self.looks.iter().any(|look| look.look_id == id) {
                    return Err(UiaError::Protocol(format!("worker reused active look id {id}")));
                }
                id.to_string()
            }
            _ => self.look_token(self.next_look),
        };

        fn assign(
            node: &mut UiaNode,
            path: &mut Vec<usize>,
            store: &LookStore,
            look_id: &str,
            index: &mut HashMap<String, (String, Vec<usize>)>,
        ) -> Result<(), UiaError> {
            let token = store.digest(&format!("{look_id}:{:?}", path));
            if store.token_index.contains_key(&token) || index.contains_key(&token) {
                return Err(UiaError::Protocol("opaque element token collision".to_string()));
            }
            node.token = token.clone();
            node.path = path.clone();
            index.insert(token, (look_id.to_string(), path.clone()));
            for (i, child) in node.children.iter_mut().enumerate() {
                path.push(i);
                assign(child, path, store, look_id, index)?;
                path.pop();
            }
            Ok(())
        }
        let mut fresh_index = HashMap::new();
        let mut root_path = vec![0usize];
        if let Some(root) = roots.first_mut() {
            assign(root, &mut root_path, self, &look_id, &mut fresh_index)?;
        }

        let stored = StoredLook {
            look_id: look_id.clone(),
            generation: self.generation,
            target: target.clone(),
            roots,
        };
        let ui_roots: Vec<UiElement> = stored.roots.iter().map(UiaNode::to_ui_element).collect();
        self.token_index.extend(fresh_index);
        self.looks.push_back(stored);
        while self.looks.len() > self.max_looks {
            if let Some(evicted) = self.looks.pop_front() {
                self.retired_looks.insert(evicted.look_id.clone());
                for (token, (look, _)) in self.token_index.iter() {
                    if *look == evicted.look_id {
                        self.retired_tokens.insert(token.clone());
                    }
                }
                self.token_index
                    .retain(|_, (look, _)| *look != evicted.look_id);
            }
        }
        if self.retired_tokens.len() > 512 {
            self.retired_tokens.clear();
        }
        if self.retired_looks.len() > 128 {
            self.retired_looks.clear();
        }
        Ok(LookRead {
            look_id,
            generation: self.generation,
            roots: ui_roots,
            truncated: walked_truncated,
            element_count,
            window_title: raw.window_title.clone(),
            target,
        })
    }

    fn resolve(
        &mut self,
        token: &str,
        expected_look: Option<&str>,
        expected_generation: Option<u64>,
    ) -> Result<LookElement, UiaError> {
        let Some((look_id, path)) = self.token_index.get(token).cloned() else {
            if self.retired_tokens.contains(token) {
                return Err(UiaError::LookEvicted(token.to_string()));
            }
            return Err(UiaError::UnknownToken(token.to_string()));
        };
        if let Some(expected) = expected_look {
            if expected != look_id {
                return Err(UiaError::TokenLookMismatch {
                    token: token.to_string(),
                    expected_look: expected.to_string(),
                    actual_look: look_id,
                });
            }
        }
        if let Some(expected) = expected_generation {
            if expected != self.generation {
                return Err(UiaError::LookGeneration {
                    expected,
                    actual: self.generation,
                });
            }
        }
        let Some(pos) = self.looks.iter().position(|look| look.look_id == look_id) else {
            return Err(UiaError::LookEvicted(token.to_string()));
        };
        let look = self
            .looks
            .get(pos)
            .ok_or_else(|| UiaError::LookEvicted(token.to_string()))?;
        let root = look
            .roots
            .get(path.first().copied().unwrap_or(usize::MAX))
            .ok_or_else(|| UiaError::UnknownToken(token.to_string()))?;
        let node = find_node(root, &path[1..])
            .ok_or_else(|| UiaError::UnknownToken(token.to_string()))?
            .clone();
        let generation = look.generation;
        let target = look.target.clone();
        // Touch LRU.
        if pos + 1 < self.looks.len() {
            if let Some(entry) = self.looks.remove(pos) {
                self.looks.push_back(entry);
            }
        }
        Ok(LookElement {
            token: token.to_string(),
            look_id,
            generation,
            target,
            path,
            node,
        })
    }

    fn look_roots(&self, look_id: &str) -> Option<(u64, Vec<UiElement>)> {
        let look = self.looks.iter().find(|look| look.look_id == look_id)?;
        Some((look.generation, look.roots.iter().map(UiaNode::to_ui_element).collect()))
    }

    fn token_binding(&self, token: &str) -> Option<TokenBinding> {
        let (look_id, path) = self.token_index.get(token)?;
        Some(TokenBinding {
            token: token.to_string(),
            look_id: look_id.clone(),
            generation: self.generation,
            path: path.clone(),
        })
    }
}

fn find_node<'a>(node: &'a UiaNode, path: &[usize]) -> Option<&'a UiaNode> {
    let mut current = node;
    for index in path {
        current = current.children.get(*index)?;
    }
    Some(current)
}

/// Worker/backend errors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiaBackendError {
    Unavailable(String),
    Closed,
    Scoped(String),
    Timeout,
    Cancelled,
    WorkerGeneration { expected: u64, actual: u64 },
    Protocol(String),
    Provider(String),
}

impl fmt::Display for UiaBackendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable(detail) => write!(f, "UIA worker unavailable: {detail}"),
            Self::Closed => f.write_str("UIA worker closed"),
            Self::Scoped(detail) => write!(f, "UIA out-of-scope access refused: {detail}"),
            Self::Timeout => f.write_str("UIA request timed out"),
            Self::Cancelled => f.write_str("UIA request was cancelled"),
            Self::WorkerGeneration { expected, actual } => {
                write!(f, "UIA worker generation mismatch (expected {expected}, got {actual})")
            }
            Self::Protocol(detail) => write!(f, "UIA protocol error: {detail}"),
            Self::Provider(detail) => write!(f, "UIA provider error: {detail}"),
        }
    }
}

/// Engine-level UIA error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiaError {
    BackendUnavailable(String),
    BackendClosed,
    OutOfScope(String),
    Timeout,
    Cancelled,
    WorkerGeneration {
        expected: u64,
        actual: u64,
    },
    Protocol(String),
    ProviderFailed(String),
    LookEvicted(String),
    UnknownToken(String),
    TokenLookMismatch {
        token: String,
        expected_look: String,
        actual_look: String,
    },
    LookGeneration {
        expected: u64,
        actual: u64,
    },
    TargetMissing(String),
    PatternUnsupported {
        pattern: UiaPatternKind,
        element: String,
    },
    SensitiveTarget {
        element: String,
    },
    ReadOnly {
        element: String,
    },
    NotFocusable {
        element: String,
        reason: String,
    },
    UnsupportedAction {
        action: String,
        reason: String,
    },
    InvalidArgument(String),
    StoreUnavailable,
    UnexpectedResponse(String),
}

impl fmt::Display for UiaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BackendUnavailable(detail) => write!(f, "UIA backend unavailable: {detail}"),
            Self::BackendClosed => f.write_str("UIA worker closed"),
            Self::OutOfScope(detail) => write!(f, "UIA target out of scope: {detail}"),
            Self::Timeout => f.write_str("UIA request timed out"),
            Self::Cancelled => f.write_str("UIA request was cancelled"),
            Self::WorkerGeneration { expected, actual } => write!(
                f,
                "UIA worker restarted (look was for generation {expected}, worker is {actual})"
            ),
            Self::Protocol(detail) => write!(f, "UIA protocol error: {detail}"),
            Self::ProviderFailed(detail) => write!(f, "UIA provider failed: {detail}"),
            Self::LookEvicted(token) => {
                write!(f, "native look for token {token} is stale or evicted")
            }
            Self::UnknownToken(token) => write!(f, "unknown native element token {token}"),
            Self::TokenLookMismatch {
                token,
                expected_look,
                actual_look,
            } => write!(f, "token {token} belongs to look {actual_look}, not {expected_look}"),
            Self::LookGeneration { expected, actual } => {
                write!(f, "UIA look generation changed (expected {expected}, current {actual})")
            }
            Self::TargetMissing(detail) => write!(f, "UIA target not found: {detail}"),
            Self::PatternUnsupported { pattern, element } => write!(
                f,
                "element {element} does not support the {} pattern",
                pattern.declared_name()
            ),
            Self::SensitiveTarget { element } => {
                write!(f, "element {element} is password/protected and refuses semantic access")
            }
            Self::ReadOnly { element } => {
                write!(f, "element {element} is read-only")
            }
            Self::NotFocusable { element, reason } => {
                write!(f, "element {element} cannot take keyboard focus: {reason}")
            }
            Self::UnsupportedAction { action, reason } => {
                write!(f, "UIA action {action} is unsupported: {reason}")
            }
            Self::InvalidArgument(detail) => write!(f, "invalid UIA argument: {detail}"),
            Self::StoreUnavailable => f.write_str("UIA look store is unavailable"),
            Self::UnexpectedResponse(detail) => write!(f, "unexpected UIA response: {detail}"),
        }
    }
}

impl std::error::Error for UiaError {}

impl From<UiaBackendError> for UiaError {
    fn from(error: UiaBackendError) -> Self {
        match error {
            UiaBackendError::Unavailable(detail) => Self::BackendUnavailable(detail),
            UiaBackendError::Closed => Self::BackendClosed,
            UiaBackendError::Scoped(detail) => Self::OutOfScope(detail),
            UiaBackendError::Timeout => Self::Timeout,
            UiaBackendError::Cancelled => Self::Cancelled,
            UiaBackendError::WorkerGeneration { expected, actual } => {
                Self::WorkerGeneration { expected, actual }
            }
            UiaBackendError::Protocol(detail) => Self::Protocol(detail),
            UiaBackendError::Provider(detail) => Self::ProviderFailed(detail),
        }
    }
}

/// Scroll direction for UIA ScrollPattern.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScrollDirection {
    Up,
    Down,
    Left,
    Right,
}

/// Scroll amount for UIA ScrollPattern.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScrollAmount {
    LargeIncrement,
    SmallIncrement,
    NoAmount,
}

/// One native worker call. The look id + child path identify the element in
/// the worker's own immutable look cache; no HWND/runtime id is sent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UiaCall {
    pub look_id: String,
    pub path: Vec<usize>,
    pub op: UiaCallOp,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum UiaCallOp {
    Invoke,
    Toggle,
    GetToggleState,
    SelectItem,
    AddToSelection,
    RemoveFromSelection,
    GetIsSelected,
    Expand,
    Collapse,
    GetExpandState,
    GetValue,
    SetValue {
        value: String,
    },
    GetRangeValue,
    SetRangeValue {
        value: f64,
    },
    Scroll {
        direction: ScrollDirection,
        amount: ScrollAmount,
    },
    Focus,
    GetFocused,
}

impl UiaCallOp {
    /// Whether this op changes external UI state (as opposed to a getter).
    pub fn is_mutating(&self) -> bool {
        !matches!(
            self,
            Self::GetToggleState
                | Self::GetIsSelected
                | Self::GetExpandState
                | Self::GetValue
                | Self::GetRangeValue
                | Self::GetFocused
        )
    }
}

/// Worker response payload for one UIA call.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "reply", rename_all = "snake_case")]
pub enum UiaCallResponse {
    Ack,
    Value {
        value: String,
    },
    Bool {
        value: bool,
    },
    Range {
        current: f64,
        min: f64,
        max: f64,
        small_change: f64,
        large_change: f64,
    },
}

/// Boundary the engine uses to talk to UIA (worker client in production, fake
/// in tests). Implementations must scope reads and reject stale generations.
pub trait UiaBackend: Send + Sync {
    fn read_look(
        &self,
        target: &LookTarget,
        limits: TreeLimits,
        generation: u64,
    ) -> Result<RawLook, UiaBackendError>;
    fn call(&self, generation: u64, call: &UiaCall) -> Result<UiaCallResponse, UiaBackendError>;
    fn backend_name(&self) -> &'static str {
        "uia"
    }
}

/// Action request for a semantic UIA operation.
#[derive(Debug, Clone, PartialEq)]
pub enum UiaAction {
    Invoke,
    Toggle,
    Select,
    AddToSelection,
    RemoveFromSelection,
    Expand,
    Collapse,
    SetValue {
        value: String,
    },
    SetRangeValue {
        value: f64,
    },
    Increment,
    Decrement,
    Focus,
    Scroll {
        direction: ScrollDirection,
        amount: ScrollAmount,
        steps: u32,
    },
}

impl UiaAction {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Invoke => "invoke",
            Self::Toggle => "toggle",
            Self::Select => "select",
            Self::AddToSelection => "add_to_selection",
            Self::RemoveFromSelection => "remove_from_selection",
            Self::Expand => "expand",
            Self::Collapse => "collapse",
            Self::SetValue { .. } => "set_value",
            Self::SetRangeValue { .. } => "set_range_value",
            Self::Increment => "increment",
            Self::Decrement => "decrement",
            Self::Focus => "focus",
            Self::Scroll { .. } => "scroll",
        }
    }

    pub fn pattern(&self) -> UiaPatternKind {
        match self {
            Self::Invoke => UiaPatternKind::Invoke,
            Self::Toggle => UiaPatternKind::Toggle,
            Self::Select | Self::AddToSelection | Self::RemoveFromSelection => {
                UiaPatternKind::SelectionItem
            }
            Self::Expand | Self::Collapse => UiaPatternKind::ExpandCollapse,
            Self::SetValue { .. } => UiaPatternKind::Value,
            Self::SetRangeValue { .. } | Self::Increment | Self::Decrement => {
                UiaPatternKind::RangeValue
            }
            Self::Focus => UiaPatternKind::Focus,
            Self::Scroll { .. } => UiaPatternKind::Scroll,
        }
    }
}

/// Result of the readback performed after a provider accepted an action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiaReadback {
    /// The action has no readback (Invoke, Scroll).
    NotAttempted,
    /// The readback confirmed the requested state.
    Verified,
    /// The readback completed and reported a different state/value.
    Mismatch { expected: String, actual: String },
    /// The readback call itself failed; provider acceptance is unchanged.
    Failed(String),
    /// A state was observed but there was no expected value to compare.
    Observed(String),
}

impl UiaReadback {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::NotAttempted => "not_attempted",
            Self::Verified => "verified",
            Self::Mismatch { .. } => "mismatch",
            Self::Failed(_) => "failed",
            Self::Observed(_) => "observed",
        }
    }
}

/// Outcome of a semantic UIA action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiaOutcome {
    pub action: &'static str,
    pub token: String,
    pub look_id: String,
    pub generation: u64,
    pub pattern: UiaPatternKind,
    /// The provider accepted the call. Never cleared by a failed readback.
    pub accepted: bool,
    pub readback: UiaReadback,
    pub completed: Option<u32>,
    pub requested: Option<u32>,
    pub detail: Option<String>,
}

/// UIA engine over a backend worker and an immutable look store.
pub struct UiaEngine {
    backend: std::sync::Arc<dyn UiaBackend>,
    looks: Mutex<LookStore>,
}

impl UiaEngine {
    pub fn new(backend: std::sync::Arc<dyn UiaBackend>) -> Self {
        Self {
            backend,
            looks: Mutex::new(LookStore::new()),
        }
    }

    pub fn with_look_store(backend: std::sync::Arc<dyn UiaBackend>, store: LookStore) -> Self {
        Self {
            backend,
            looks: Mutex::new(store),
        }
    }

    pub fn backend_name(&self) -> &'static str {
        self.backend.backend_name()
    }

    pub fn generation(&self) -> Result<u64, UiaError> {
        let looks = self.looks.lock().map_err(|_| UiaError::StoreUnavailable)?;
        Ok(looks.generation())
    }

    /// Invalidate all looks/tokens and advance the generation. Called whenever
    /// the worker restarts or its process generation changes.
    pub fn invalidate(&self) -> Result<u64, UiaError> {
        let mut looks = self.looks.lock().map_err(|_| UiaError::StoreUnavailable)?;
        Ok(looks.invalidate())
    }

    /// Invalidate all looks/tokens and align the generation with a worker
    /// that restarted and reported `generation`.
    pub fn invalidate_to_generation(&self, generation: u64) -> Result<u64, UiaError> {
        let mut looks = self.looks.lock().map_err(|_| UiaError::StoreUnavailable)?;
        Ok(looks.invalidate_to(generation))
    }

    pub fn look_count(&self) -> Result<usize, UiaError> {
        let looks = self.looks.lock().map_err(|_| UiaError::StoreUnavailable)?;
        Ok(looks.len())
    }

    /// Read a new bounded look for an exact live window identity.
    pub fn read_tree(&self, target: &LookTarget, limits: TreeLimits) -> Result<LookRead, UiaError> {
        let generation = self.generation()?;
        let raw = match self.backend.read_look(target, limits.clamped(), generation) {
            Ok(raw) => raw,
            Err(UiaBackendError::WorkerGeneration { expected, actual }) => {
                if actual > expected {
                    self.invalidate_to_generation(actual)?;
                }
                return Err(UiaError::WorkerGeneration { expected, actual });
            }
            Err(error) => return Err(UiaError::from(error)),
        };
        if raw.worker_generation != generation {
            self.invalidate_to_generation(raw.worker_generation)?;
            return Err(UiaError::WorkerGeneration {
                expected: generation,
                actual: raw.worker_generation,
            });
        }
        let mut looks = self.looks.lock().map_err(|_| UiaError::StoreUnavailable)?;
        if looks.generation() != generation {
            // A restart happened while the read was in flight.
            return Err(UiaError::WorkerGeneration {
                expected: generation,
                actual: looks.generation(),
            });
        }
        looks.insert(target.clone(), &raw, limits)
    }

    pub fn look_tree(&self, look_id: &str) -> Result<(u64, Vec<UiElement>), UiaError> {
        let looks = self.looks.lock().map_err(|_| UiaError::StoreUnavailable)?;
        looks
            .look_roots(look_id)
            .ok_or_else(|| UiaError::LookEvicted(look_id.to_string()))
    }

    pub fn token_binding(&self, token: &str) -> Result<Option<TokenBinding>, UiaError> {
        let looks = self.looks.lock().map_err(|_| UiaError::StoreUnavailable)?;
        Ok(looks.token_binding(token))
    }

    pub fn resolve_token(&self, token: &str) -> Result<LookElement, UiaError> {
        self.resolve_bound(token, None, None)
    }

    pub fn resolve_bound(
        &self,
        token: &str,
        look_id: Option<&str>,
        generation: Option<u64>,
    ) -> Result<LookElement, UiaError> {
        let mut looks = self.looks.lock().map_err(|_| UiaError::StoreUnavailable)?;
        looks.resolve(token, look_id, generation)
    }

    fn backend_call(
        &self,
        element: &LookElement,
        op: UiaCallOp,
    ) -> Result<UiaCallResponse, UiaError> {
        let call = UiaCall {
            look_id: element.look_id.clone(),
            path: element.path.clone(),
            op,
        };
        match self.backend.call(element.generation, &call) {
            Ok(response) => Ok(response),
            Err(UiaBackendError::WorkerGeneration { expected, actual }) => {
                if actual > expected {
                    if let Err(error) = self.invalidate_to_generation(actual) {
                        tracing::warn!("[computer] failed to invalidate UIA look store: {error}");
                    }
                }
                Err(UiaError::WorkerGeneration { expected, actual })
            }
            Err(error) => Err(UiaError::from(error)),
        }
    }

    fn precheck(&self, element: &LookElement, pattern: UiaPatternKind) -> Result<(), UiaError> {
        if element.node.is_sensitive() {
            return Err(UiaError::SensitiveTarget { element: element.token.clone() });
        }
        if !element.node.supports(pattern) {
            return Err(UiaError::PatternUnsupported {
                pattern,
                element: element.token.clone(),
            });
        }
        Ok(())
    }

    fn expect_value(&self, response: UiaCallResponse) -> Result<String, UiaError> {
        match response {
            UiaCallResponse::Value { value } => Ok(value),
            other => Err(UiaError::UnexpectedResponse(format!("expected value, got {other:?}"))),
        }
    }

    fn expect_bool(&self, response: UiaCallResponse) -> Result<bool, UiaError> {
        match response {
            UiaCallResponse::Bool { value } => Ok(value),
            other => Err(UiaError::UnexpectedResponse(format!("expected bool, got {other:?}"))),
        }
    }

    fn expect_range(&self, response: UiaCallResponse) -> Result<UiaRange, UiaError> {
        match response {
            UiaCallResponse::Range {
                current,
                min,
                max,
                small_change,
                large_change,
            } => Ok(UiaRange {
                current,
                min,
                max,
                small_change,
                large_change,
            }),
            other => Err(UiaError::UnexpectedResponse(format!("expected range, got {other:?}"))),
        }
    }

    fn expect_ack(&self, response: UiaCallResponse) -> Result<(), UiaError> {
        match response {
            UiaCallResponse::Ack => Ok(()),
            other => Err(UiaError::UnexpectedResponse(format!("expected ack, got {other:?}"))),
        }
    }

    /// Read a Value pattern without mutating anything.
    pub fn read_value(&self, token: &str) -> Result<String, UiaError> {
        let element = self.resolve_token(token)?;
        self.read_value_resolved(&element)
    }

    fn read_value_resolved(&self, element: &LookElement) -> Result<String, UiaError> {
        self.precheck(element, UiaPatternKind::Value)?;
        let response = self.backend_call(element, UiaCallOp::GetValue)?;
        self.expect_value(response)
    }

    /// Read a RangeValue pattern without mutating anything.
    pub fn read_range_value(&self, token: &str) -> Result<UiaRange, UiaError> {
        let element = self.resolve_token(token)?;
        self.read_range_resolved(&element)
    }

    fn read_range_resolved(&self, element: &LookElement) -> Result<UiaRange, UiaError> {
        self.precheck(element, UiaPatternKind::RangeValue)?;
        let response = self.backend_call(element, UiaCallOp::GetRangeValue)?;
        self.expect_range(response)
    }

    pub fn read_toggle_state(&self, token: &str) -> Result<bool, UiaError> {
        let element = self.resolve_token(token)?;
        self.precheck(&element, UiaPatternKind::Toggle)?;
        let response = self.backend_call(&element, UiaCallOp::GetToggleState)?;
        self.expect_bool(response)
    }

    pub fn read_expanded(&self, token: &str) -> Result<bool, UiaError> {
        let element = self.resolve_token(token)?;
        self.precheck(&element, UiaPatternKind::ExpandCollapse)?;
        let response = self.backend_call(&element, UiaCallOp::GetExpandState)?;
        self.expect_bool(response)
    }

    pub fn read_selected(&self, token: &str) -> Result<bool, UiaError> {
        let element = self.resolve_token(token)?;
        self.precheck(&element, UiaPatternKind::SelectionItem)?;
        let response = self.backend_call(&element, UiaCallOp::GetIsSelected)?;
        self.expect_bool(response)
    }

    pub fn read_focused(&self, token: &str) -> Result<bool, UiaError> {
        let element = self.resolve_token(token)?;
        let response = self.backend_call(&element, UiaCallOp::GetFocused)?;
        self.expect_bool(response)
    }

    /// Perform a semantic UIA action. There is no coordinate/input fallback:
    /// unsupported patterns, sensitive targets and non-focusable elements are
    /// refused before the worker is called.
    pub fn perform(&self, token: &str, action: UiaAction) -> Result<UiaOutcome, UiaError> {
        let element = self.resolve_token(token)?;
        self.perform_resolved(&element, action)
    }

    /// Perform a semantic action against a token bound to a specific look and
    /// generation (used by snapshot-bound callers).
    pub fn perform_bound(
        &self,
        token: &str,
        look_id: &str,
        generation: u64,
        action: UiaAction,
    ) -> Result<UiaOutcome, UiaError> {
        let element = self.resolve_bound(token, Some(look_id), Some(generation))?;
        self.perform_resolved(&element, action)
    }

    fn perform_resolved(
        &self,
        element: &LookElement,
        action: UiaAction,
    ) -> Result<UiaOutcome, UiaError> {
        let pattern = action.pattern();
        self.precheck(element, pattern)?;
        match action {
            UiaAction::Invoke => {
                let response = self.backend_call(element, UiaCallOp::Invoke)?;
                self.expect_ack(response)?;
                Ok(self.outcome(element, "invoke", pattern, UiaReadback::NotAttempted))
            }
            UiaAction::Toggle => {
                let response = self.backend_call(element, UiaCallOp::Toggle)?;
                self.expect_ack(response)?;
                let readback = match self.backend_call(element, UiaCallOp::GetToggleState) {
                    Ok(response) => match self.expect_bool(response) {
                        Ok(state) => UiaReadback::Observed(state.to_string()),
                        Err(error) => UiaReadback::Failed(error.to_string()),
                    },
                    Err(error) => UiaReadback::Failed(error.to_string()),
                };
                Ok(self.outcome(element, "toggle", pattern, readback))
            }
            UiaAction::Select | UiaAction::AddToSelection | UiaAction::RemoveFromSelection => {
                let (name, expected, op) = match action {
                    UiaAction::Select => ("select", true, UiaCallOp::SelectItem),
                    UiaAction::AddToSelection => {
                        ("add_to_selection", true, UiaCallOp::AddToSelection)
                    }
                    UiaAction::RemoveFromSelection => {
                        ("remove_from_selection", false, UiaCallOp::RemoveFromSelection)
                    }
                    _ => unreachable!("matched selection action"),
                };
                let response = self.backend_call(element, op)?;
                self.expect_ack(response)?;
                let readback = self.selected_readback(element, expected);
                Ok(self.outcome(element, name, pattern, readback))
            }
            UiaAction::Expand | UiaAction::Collapse => {
                let (name, expected, op) = match action {
                    UiaAction::Expand => ("expand", true, UiaCallOp::Expand),
                    UiaAction::Collapse => ("collapse", false, UiaCallOp::Collapse),
                    _ => unreachable!("matched expand action"),
                };
                let response = self.backend_call(element, op)?;
                self.expect_ack(response)?;
                let readback = match self.backend_call(element, UiaCallOp::GetExpandState) {
                    Ok(response) => match self.expect_bool(response) {
                        Ok(actual) if actual == expected => UiaReadback::Verified,
                        Ok(actual) => UiaReadback::Mismatch {
                            expected: expected.to_string(),
                            actual: actual.to_string(),
                        },
                        Err(error) => UiaReadback::Failed(error.to_string()),
                    },
                    Err(error) => UiaReadback::Failed(error.to_string()),
                };
                Ok(self.outcome(element, name, pattern, readback))
            }
            UiaAction::SetValue { value } => {
                if element.node.value_read_only != Some(false) {
                    return Err(UiaError::ReadOnly { element: element.token.clone() });
                }
                let response =
                    self.backend_call(element, UiaCallOp::SetValue { value: value.clone() })?;
                self.expect_ack(response)?;
                let readback = match self.backend_call(element, UiaCallOp::GetValue) {
                    Ok(response) => match self.expect_value(response) {
                        Ok(actual) if actual == value => UiaReadback::Verified,
                        Ok(actual) => UiaReadback::Mismatch {
                            expected: value.clone(),
                            actual,
                        },
                        Err(error) => UiaReadback::Failed(error.to_string()),
                    },
                    Err(error) => UiaReadback::Failed(error.to_string()),
                };
                Ok(self.outcome(element, "set_value", pattern, readback))
            }
            UiaAction::SetRangeValue { value } => {
                let Some(range) = element.node.range else {
                    return Err(UiaError::InvalidArgument(
                        "element has no range metadata".to_string(),
                    ));
                };
                if range.read_only {
                    return Err(UiaError::ReadOnly { element: element.token.clone() });
                }
                if !value.is_finite() || value < range.min || value > range.max {
                    return Err(UiaError::InvalidArgument(format!(
                        "value {value} is outside [{}, {}]",
                        range.min, range.max
                    )));
                }
                let response = self.backend_call(element, UiaCallOp::SetRangeValue { value })?;
                self.expect_ack(response)?;
                let readback = match self.backend_call(element, UiaCallOp::GetRangeValue) {
                    Ok(response) => match self.expect_range(response) {
                        Ok(actual) if (actual.current - value).abs() <= 1e-6 => {
                            UiaReadback::Verified
                        }
                        Ok(actual) => UiaReadback::Mismatch {
                            expected: value.to_string(),
                            actual: actual.current.to_string(),
                        },
                        Err(error) => UiaReadback::Failed(error.to_string()),
                    },
                    Err(error) => UiaReadback::Failed(error.to_string()),
                };
                Ok(self.outcome(element, "set_range_value", pattern, readback))
            }
            UiaAction::Increment | UiaAction::Decrement => {
                let Some(range) = element.node.range else {
                    return Err(UiaError::InvalidArgument(
                        "element has no range metadata".to_string(),
                    ));
                };
                if range.read_only {
                    return Err(UiaError::ReadOnly { element: element.token.clone() });
                }
                let fresh =
                    self.expect_range(self.backend_call(element, UiaCallOp::GetRangeValue)?)?;
                if !fresh.small_change.is_finite() || fresh.small_change <= 0.0 {
                    return Err(UiaError::InvalidArgument(
                        "RangeValue SmallChange must be finite and positive for increment/decrement"
                            .to_string(),
                    ));
                }
                let value = if matches!(action, UiaAction::Increment) {
                    fresh.current + fresh.small_change
                } else {
                    fresh.current - fresh.small_change
                };
                if !value.is_finite() || value < fresh.min || value > fresh.max {
                    return Err(UiaError::InvalidArgument(format!(
                        "resulting RangeValue {value} is outside [{}, {}]",
                        fresh.min, fresh.max
                    )));
                }
                let response = self.backend_call(element, UiaCallOp::SetRangeValue { value })?;
                self.expect_ack(response)?;
                let readback = match self.backend_call(element, UiaCallOp::GetRangeValue) {
                    Ok(response) => match self.expect_range(response) {
                        Ok(actual) if (actual.current - value).abs() <= 1e-6 => {
                            UiaReadback::Verified
                        }
                        Ok(actual) => UiaReadback::Mismatch {
                            expected: value.to_string(),
                            actual: actual.current.to_string(),
                        },
                        Err(error) => UiaReadback::Failed(error.to_string()),
                    },
                    Err(error) => UiaReadback::Failed(error.to_string()),
                };
                let name = if matches!(action, UiaAction::Increment) {
                    "increment"
                } else {
                    "decrement"
                };
                Ok(self.outcome(element, name, pattern, readback))
            }
            UiaAction::Focus => {
                // Recheck the immutable observation: both properties must be
                // positively known. Unknown/absent is refused.
                if element.node.enabled != Tri::Known(true) {
                    return Err(UiaError::NotFocusable {
                        element: element.token.clone(),
                        reason: format!("enabled is {}", element.node.enabled),
                    });
                }
                if element.node.keyboard_focusable != Some(true) {
                    return Err(UiaError::NotFocusable {
                        element: element.token.clone(),
                        reason: format!(
                            "keyboard_focusable is {:?}",
                            element.node.keyboard_focusable
                        ),
                    });
                }
                let response = self.backend_call(element, UiaCallOp::Focus)?;
                self.expect_ack(response)?;
                let readback = match self.backend_call(element, UiaCallOp::GetFocused) {
                    Ok(response) => match self.expect_bool(response) {
                        Ok(true) => UiaReadback::Verified,
                        Ok(false) => UiaReadback::Mismatch {
                            expected: "true".to_string(),
                            actual: "false".to_string(),
                        },
                        Err(error) => UiaReadback::Failed(error.to_string()),
                    },
                    Err(error) => UiaReadback::Failed(error.to_string()),
                };
                Ok(self.outcome(element, "focus", pattern, readback))
            }
            UiaAction::Scroll { direction, amount, steps } => {
                if !(1..=64).contains(&steps) {
                    return Err(UiaError::InvalidArgument(format!(
                        "scroll steps {steps} must be between 1 and 64"
                    )));
                }
                let mut completed = 0u32;
                let mut failure = None;
                for _ in 0..steps {
                    match self.backend_call(element, UiaCallOp::Scroll { direction, amount }) {
                        Ok(response) => match self.expect_ack(response) {
                            Ok(()) => completed += 1,
                            Err(error) => {
                                failure = Some(error.to_string());
                                break;
                            }
                        },
                        Err(error) => {
                            failure = Some(error.to_string());
                            break;
                        }
                    }
                }
                Ok(UiaOutcome {
                    action: "scroll",
                    token: element.token.clone(),
                    look_id: element.look_id.clone(),
                    generation: element.generation,
                    pattern,
                    accepted: completed > 0,
                    readback: UiaReadback::NotAttempted,
                    completed: Some(completed),
                    requested: Some(steps),
                    detail: failure,
                })
            }
        }
    }

    fn selected_readback(&self, element: &LookElement, expected: bool) -> UiaReadback {
        match self.backend_call(element, UiaCallOp::GetIsSelected) {
            Ok(response) => match self.expect_bool(response) {
                Ok(actual) if actual == expected => UiaReadback::Verified,
                Ok(actual) => UiaReadback::Mismatch {
                    expected: expected.to_string(),
                    actual: actual.to_string(),
                },
                Err(error) => UiaReadback::Failed(error.to_string()),
            },
            Err(error) => UiaReadback::Failed(error.to_string()),
        }
    }

    fn outcome(
        &self,
        element: &LookElement,
        action: &'static str,
        pattern: UiaPatternKind,
        readback: UiaReadback,
    ) -> UiaOutcome {
        UiaOutcome {
            action,
            token: element.token.clone(),
            look_id: element.look_id.clone(),
            generation: element.generation,
            pattern,
            accepted: true,
            readback,
            completed: None,
            requested: None,
            detail: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;

    const PID: u32 = 4242;
    const GEN: u64 = 7;
    const HWND: u64 = 0x1a2b;

    fn target() -> LookTarget {
        LookTarget::new(WindowIdentity::new(HWND, PID, GEN))
    }

    fn root_node() -> RawUiaNode {
        let mut root = RawUiaNode::leaf(PID, GEN, "ControlType.Window");
        root.hwnd = Some(HWND);
        root.name = Some("Demo Window".to_string());
        root.keyboard_focusable = Some(false);
        root.patterns = vec![UiaPatternKind::Focus];
        root
    }

    fn raw_with(root: RawUiaNode) -> RawLook {
        RawLook {
            worker_generation: 1,
            look_id: None,
            roots: vec![root],
            truncated: false,
            window_title: Some("Demo".to_string()),
        }
    }

    #[derive(Default)]
    struct FakeState {
        responses: HashMap<String, Vec<Result<UiaCallResponse, UiaBackendError>>>,
        call_log: Vec<UiaCall>,
        read_generation: Option<u64>,
        raw: Option<RawLook>,
        read_error: Option<UiaBackendError>,
        call_error: Option<UiaBackendError>,
        read_targets: Vec<LookTarget>,
    }

    struct FakeBackend {
        state: Mutex<FakeState>,
        backend_name: &'static str,
    }

    impl FakeBackend {
        fn new(raw: RawLook) -> Arc<Self> {
            let state = FakeState {
                raw: Some(raw),
                ..Default::default()
            };
            Arc::new(Self {
                state: Mutex::new(state),
                backend_name: "fake-uia",
            })
        }

        fn with_raw(mut raw: RawLook, generation: u64) -> Arc<Self> {
            raw.worker_generation = generation;
            let backend = Self::new(raw);
            if let Ok(mut state) = backend.state.lock() {
                state.read_generation = Some(generation);
            }
            backend
        }

        fn push_response(&self, key: &str, response: UiaCallResponse) {
            if let Ok(mut state) = self.state.lock() {
                state
                    .responses
                    .entry(key.to_string())
                    .or_default()
                    .push(Ok(response));
            }
        }

        fn push_error(&self, key: &str, detail: &str) {
            if let Ok(mut state) = self.state.lock() {
                state
                    .responses
                    .entry(key.to_string())
                    .or_default()
                    .push(Err(UiaBackendError::Provider(detail.to_string())));
            }
        }

        fn calls(&self) -> Vec<UiaCall> {
            self.state
                .lock()
                .map(|s| s.call_log.clone())
                .unwrap_or_default()
        }
    }

    impl UiaBackend for FakeBackend {
        fn read_look(
            &self,
            target: &LookTarget,
            _limits: TreeLimits,
            generation: u64,
        ) -> Result<RawLook, UiaBackendError> {
            let mut state = self.state.lock().map_err(|_| UiaBackendError::Closed)?;
            state.read_targets.push(target.clone());
            if let Some(error) = state.read_error.clone() {
                return Err(error);
            }
            let mut raw = state
                .raw
                .clone()
                .ok_or_else(|| UiaBackendError::Unavailable("no fake look".to_string()))?;
            raw.worker_generation = state.read_generation.unwrap_or(generation);
            Ok(raw)
        }

        fn call(
            &self,
            _generation: u64,
            call: &UiaCall,
        ) -> Result<UiaCallResponse, UiaBackendError> {
            let mut state = self.state.lock().map_err(|_| UiaBackendError::Closed)?;
            state.call_log.push(call.clone());
            if let Some(error) = state.call_error.clone() {
                return Err(error);
            }
            let key = format!("{:?}", call.op);
            if let Some(queue) = state.responses.get_mut(&key) {
                if !queue.is_empty() {
                    return queue.remove(0);
                }
            }
            Ok(match call.op {
                UiaCallOp::GetValue => UiaCallResponse::Value { value: "initial".to_string() },
                UiaCallOp::GetRangeValue => UiaCallResponse::Range {
                    current: 10.0,
                    min: 0.0,
                    max: 100.0,
                    small_change: 1.0,
                    large_change: 10.0,
                },
                UiaCallOp::GetToggleState | UiaCallOp::GetExpandState => {
                    UiaCallResponse::Bool { value: true }
                }
                UiaCallOp::GetIsSelected | UiaCallOp::GetFocused => {
                    UiaCallResponse::Bool { value: true }
                }
                _ => UiaCallResponse::Ack,
            })
        }

        fn backend_name(&self) -> &'static str {
            self.backend_name
        }
    }

    fn button(name: &str) -> RawUiaNode {
        let mut node = RawUiaNode::leaf(PID, GEN, "ControlType.Button");
        node.name = Some(name.to_string());
        node.patterns = vec![UiaPatternKind::Invoke, UiaPatternKind::Focus];
        node.keyboard_focusable = Some(true);
        node.bounds = Some(Rect::new(10, 20, 100, 40));
        node
    }

    fn read_one(root: RawUiaNode) -> (UiaEngine, Arc<FakeBackend>, LookRead) {
        let backend = FakeBackend::with_raw(raw_with(root), 1);
        let engine = UiaEngine::new(backend.clone());
        let read = engine
            .read_tree(&target(), TreeLimits::default())
            .expect("read");
        (engine, backend, read)
    }

    #[test]
    fn look_assigns_opaque_tokens_and_exposes_tree() {
        let mut root = root_node();
        root.children = vec![button("Save")];
        root.children_count = Some(1);
        let (_engine, _backend, read) = read_one(root);
        assert_eq!(read.element_count, 2);
        assert_eq!(read.roots.len(), 1);
        let ui = &read.roots[0];
        assert_eq!(ui.role, "Window");
        assert_eq!(ui.children.len(), 1);
        let child = &ui.children[0];
        assert_eq!(child.role, "Button");
        assert!(child.id.starts_with("uat_"));
        assert!(!child.id.contains("4242"));
        assert_eq!(child.label.as_deref(), Some("Save"));
        assert_eq!(child.bounds, Some(Rect::new(10, 20, 100, 40)));
        assert!(child
            .actions
            .as_ref()
            .is_some_and(|a| a.contains(&"Invoke".to_string())));
    }

    #[test]
    fn wrong_pid_hwnd_or_generation_is_target_missing() {
        for (label, mutate) in [
            ("pid", (|n: &mut RawUiaNode| n.pid = 999) as fn(&mut RawUiaNode)),
            ("gen", |n: &mut RawUiaNode| n.process_generation = 99),
            ("hwnd", |n: &mut RawUiaNode| n.hwnd = Some(0xdead)),
        ] {
            let mut root = root_node();
            mutate(&mut root);
            let backend = FakeBackend::with_raw(raw_with(root), 1);
            let engine = UiaEngine::new(backend);
            let err = engine
                .read_tree(&target(), TreeLimits::default())
                .expect_err("scope mismatch must fail");
            assert!(matches!(err, UiaError::TargetMissing(_)), "{label}: {err:?}");
            assert_eq!(engine.look_count().expect("look count"), 0);
        }
    }

    #[test]
    fn children_from_foreign_process_or_generation_are_not_followed() {
        let mut root = root_node();
        let mut foreign_pid = button("ForeignPid");
        foreign_pid.pid = 999;
        let mut foreign_gen = button("ForeignGen");
        foreign_gen.process_generation = 1234;
        let own = button("Own");
        root.children = vec![foreign_pid, own, foreign_gen];
        let (_engine, _backend, read) = read_one(root);
        let children = &read.roots[0].children;
        assert_eq!(children.len(), 1);
        assert_eq!(children[0].label.as_deref(), Some("Own"));
    }

    #[test]
    fn bounded_walk_caps_depth_nodes_and_children_and_marks_truncated() {
        let mut root = root_node();
        let mut deeper = button("deeper");
        deeper.children = vec![button("too_deep")];
        let mut deep = button("deep");
        deep.children = vec![deeper];
        let mut many = button("many");
        many.children = vec![button("c1"), button("c2"), button("c3")];
        root.children = vec![deep, many];
        let backend = FakeBackend::with_raw(raw_with(root), 1);
        let engine = UiaEngine::new(backend);
        let read = engine
            .read_tree(
                &target(),
                TreeLimits {
                    max_depth: 2,
                    max_nodes: 8,
                    max_children: 2,
                },
            )
            .expect("read");
        assert!(read.truncated);
        assert_eq!(read.element_count, 6);
        assert!(read.roots[0].children.len() <= 2);
        // `many` had 3 children but the child cap kept 2 and marked it
        // truncated.
        let many_ui = read.roots[0]
            .children
            .iter()
            .find(|c| c.label.as_deref() == Some("many"))
            .expect("many kept");
        assert_eq!(many_ui.children.len(), 2);
        assert!(many_ui.truncated);
        // `deeper` sits at max depth, so its child was not followed and the
        // node is marked truncated.
        let deep_ui = read.roots[0]
            .children
            .iter()
            .find(|c| c.label.as_deref() == Some("deep"))
            .expect("deep kept");
        assert_eq!(deep_ui.children.len(), 1);
        let deeper_ui = &deep_ui.children[0];
        assert_eq!(deeper_ui.label.as_deref(), Some("deeper"));
        assert!(deeper_ui.children.is_empty());
        assert!(deeper_ui.truncated);
        assert!(!deep_ui.truncated);
    }

    #[test]
    fn look_store_keeps_at_most_eight_lru_and_evicts_tokens() {
        let mut root = root_node();
        root.children = vec![button("Target")];
        let backend = FakeBackend::with_raw(raw_with(root), 1);
        let engine = UiaEngine::new(backend);
        let mut token_of_look = Vec::new();
        for _ in 0..MAX_NATIVE_LOOKS {
            let read = engine
                .read_tree(&target(), TreeLimits::default())
                .expect("read");
            token_of_look.push(read.roots[0].children[0].id.clone());
        }
        assert_eq!(engine.look_count().expect("count"), 8);
        // Touch look 0 so look 1 becomes the oldest.
        assert!(engine.resolve_token(&token_of_look[0]).is_ok());
        let ninth = engine
            .read_tree(&target(), TreeLimits::default())
            .expect("ninth");
        assert_eq!(engine.look_count().expect("count"), 8);
        assert!(engine.resolve_token(&token_of_look[1]).is_err());
        assert!(engine.resolve_token(&token_of_look[0]).is_ok());
        assert!(engine.resolve_token(&ninth.roots[0].children[0].id).is_ok());
        let err = engine
            .resolve_token(&token_of_look[1])
            .expect_err("evicted token must be stale");
        assert!(matches!(err, UiaError::LookEvicted(_)), "{err:?}");
    }

    #[test]
    fn aligning_to_worker_generation_does_not_outrun_it() {
        let mut store = LookStore::new();
        assert_eq!(store.generation(), 1);
        assert_eq!(store.invalidate_to(5), 5);
        assert_eq!(store.generation(), 5);
        // A stale report must not lower or overshoot the current generation.
        assert_eq!(store.invalidate_to(3), 5);
        assert_eq!(store.invalidate_to(5), 5);
    }

    #[test]
    fn worker_generation_change_invalidates_previous_looks_and_tokens() {
        let mut root = root_node();
        root.children = vec![button("Save")];
        let backend = FakeBackend::with_raw(raw_with(root), 1);
        let engine = UiaEngine::new(backend.clone());
        let read = engine
            .read_tree(&target(), TreeLimits::default())
            .expect("read");
        let token = read.roots[0].children[0].id.clone();
        assert_eq!(engine.generation().expect("gen"), 1);
        let new_gen = engine.invalidate().expect("invalidate");
        assert_eq!(new_gen, 2);
        let err = engine.resolve_token(&token).expect_err("old token stale");
        assert!(matches!(err, UiaError::LookEvicted(_)), "{err:?}");
        // Worker reports an old generation -> rejected and never inserted.
        if let Ok(mut state) = backend.state.lock() {
            state.read_generation = Some(1);
        }
        let err = engine
            .read_tree(&target(), TreeLimits::default())
            .expect_err("stale worker generation rejected");
        assert_eq!(err, UiaError::WorkerGeneration { expected: 2, actual: 1 });
        assert_eq!(engine.look_count().expect("count"), 0);
    }

    #[test]
    fn token_bound_to_look_rejects_wrong_look_or_generation() {
        let mut root = root_node();
        root.children = vec![button("A")];
        let backend = FakeBackend::with_raw(raw_with(root.clone()), 1);
        let engine = UiaEngine::new(backend);
        let first = engine
            .read_tree(&target(), TreeLimits::default())
            .expect("first");
        let second = engine
            .read_tree(&target(), TreeLimits::default())
            .expect("second");
        let token = first.roots[0].children[0].id.clone();
        let err = engine
            .perform_bound(&token, &second.look_id, second.generation, UiaAction::Invoke)
            .expect_err("token/look mismatch");
        assert!(matches!(err, UiaError::TokenLookMismatch { .. }), "{err:?}");
        let err = engine
            .perform_bound(&token, &first.look_id, first.generation + 1, UiaAction::Invoke)
            .expect_err("generation mismatch");
        assert!(matches!(err, UiaError::LookGeneration { .. }), "{err:?}");
        assert!(engine
            .perform_bound(&token, &first.look_id, first.generation, UiaAction::Invoke)
            .is_ok());
    }

    #[test]
    fn pattern_authority_refuses_unsupported_without_backend_call() {
        let mut root = root_node();
        let mut label = RawUiaNode::leaf(PID, GEN, "ControlType.Text");
        label.name = Some("Static".to_string());
        label.patterns = vec![]; // no Invoke authority
        root.children = vec![label];
        let (engine, backend, read) = read_one(root);
        let token = read.roots[0].children[0].id.clone();
        let err = engine
            .perform(&token, UiaAction::Invoke)
            .expect_err("unsupported invoke refused");
        assert_eq!(
            err,
            UiaError::PatternUnsupported {
                pattern: UiaPatternKind::Invoke,
                element: token.clone()
            }
        );
        assert!(backend.calls().is_empty());
        assert!(engine.read_value(&token).is_err());
        assert!(backend.calls().is_empty());
    }

    #[test]
    fn readonly_value_and_range_reads_only_call_getters() {
        let mut root = root_node();
        let mut edit = button("Name");
        edit.patterns = vec![UiaPatternKind::Value, UiaPatternKind::RangeValue];
        edit.value = Some("hello".to_string());
        edit.value_read_only = Some(true);
        edit.range = Some(RawRange {
            current: 5.0,
            min: 0.0,
            max: 10.0,
            read_only: true,
        });
        root.children = vec![edit];
        let (engine, backend, read) = read_one(root);
        let token = read.roots[0].children[0].id.clone();

        let value = engine.read_value(&token).expect("read value");
        assert_eq!(value, "initial"); // fake default GetValue
        let range = engine.read_range_value(&token).expect("read range");
        assert_eq!(range.current, 10.0);

        let calls = backend.calls();
        assert!(calls.iter().all(|call| !call.op.is_mutating()));
        assert!(matches!(calls[0].op, UiaCallOp::GetValue));
        assert!(matches!(calls[1].op, UiaCallOp::GetRangeValue));

        let err = engine
            .perform(&token, UiaAction::SetValue { value: "new".into() })
            .expect_err("readonly value refuses write");
        assert!(matches!(err, UiaError::ReadOnly { .. }), "{err:?}");
        let err = engine
            .perform(&token, UiaAction::SetRangeValue { value: 6.0 })
            .expect_err("readonly range refuses write");
        assert!(matches!(err, UiaError::ReadOnly { .. }), "{err:?}");
        // Still only the two read calls occurred.
        assert_eq!(backend.calls().len(), 2);
    }

    #[test]
    fn value_set_validates_range_and_preserves_acceptance_on_readback_failure() {
        let mut root = root_node();
        let mut edit = button("Range");
        edit.patterns = vec![UiaPatternKind::RangeValue];
        edit.range = Some(RawRange {
            current: 5.0,
            min: 0.0,
            max: 10.0,
            read_only: false,
        });
        root.children = vec![edit];
        let (engine, backend, read) = read_one(root);
        let token = read.roots[0].children[0].id.clone();

        // Out of range refused before backend.
        let err = engine
            .perform(&token, UiaAction::SetRangeValue { value: 11.0 })
            .expect_err("out of range");
        assert!(matches!(err, UiaError::InvalidArgument(_)));
        assert!(backend.calls().is_empty());

        // Provider accepts SetRangeValue, readback fails.
        backend.push_response("SetRangeValue { value: 6.0 }", UiaCallResponse::Ack);
        backend.push_response(
            "GetRangeValue",
            UiaCallResponse::Range {
                current: 6.0,
                min: 0.0,
                max: 10.0,
                small_change: 1.0,
                large_change: 5.0,
            },
        );
        let outcome = engine
            .perform(&token, UiaAction::SetRangeValue { value: 6.0 })
            .expect("set range");
        assert!(outcome.accepted);
        assert_eq!(outcome.readback, UiaReadback::Verified);

        // Now readback returns garbage -> failed, but accepted remains true.
        backend.push_response("SetRangeValue { value: 7.0 }", UiaCallResponse::Ack);
        backend.push_response("GetRangeValue", UiaCallResponse::Value { value: "garbage".into() });
        let outcome = engine
            .perform(&token, UiaAction::SetRangeValue { value: 7.0 })
            .expect("set range second");
        assert!(outcome.accepted);
        assert!(matches!(outcome.readback, UiaReadback::Failed(_)));
    }

    #[test]
    fn range_increment_decrement_verify_readback_and_refuse_invalid_edges() {
        let mut root = root_node();
        let mut edit = button("Range");
        edit.patterns = vec![UiaPatternKind::RangeValue];
        edit.range = Some(RawRange {
            current: 5.0,
            min: 0.0,
            max: 10.0,
            read_only: false,
        });
        root.children = vec![edit];
        let (engine, backend, read) = read_one(root);
        let range_token = read.roots[0].children[0].id.clone();

        backend.push_response(
            "GetRangeValue",
            UiaCallResponse::Range {
                current: 5.0,
                min: 0.0,
                max: 10.0,
                small_change: 1.0,
                large_change: 5.0,
            },
        );
        backend.push_response("SetRangeValue { value: 6.0 }", UiaCallResponse::Ack);
        backend.push_response(
            "GetRangeValue",
            UiaCallResponse::Range {
                current: 6.0,
                min: 0.0,
                max: 10.0,
                small_change: 1.0,
                large_change: 5.0,
            },
        );
        let outcome = engine
            .perform(&range_token, UiaAction::Increment)
            .expect("increment");
        assert!(outcome.accepted);
        assert_eq!(outcome.readback, UiaReadback::Verified);

        backend.push_response(
            "GetRangeValue",
            UiaCallResponse::Range {
                current: 6.0,
                min: 0.0,
                max: 10.0,
                small_change: 1.0,
                large_change: 5.0,
            },
        );
        backend.push_response("SetRangeValue { value: 5.0 }", UiaCallResponse::Ack);
        backend.push_response(
            "GetRangeValue",
            UiaCallResponse::Range {
                current: 5.0,
                min: 0.0,
                max: 10.0,
                small_change: 1.0,
                large_change: 5.0,
            },
        );
        let outcome = engine
            .perform(&range_token, UiaAction::Decrement)
            .expect("decrement");
        assert!(outcome.accepted);
        assert_eq!(outcome.readback, UiaReadback::Verified);

        // SmallChange must be finite and positive; no LargeChange/1.0 guess.
        let before_invalid = backend.calls().len();
        backend.push_response(
            "GetRangeValue",
            UiaCallResponse::Range {
                current: 5.0,
                min: 0.0,
                max: 10.0,
                small_change: 0.0,
                large_change: 5.0,
            },
        );
        let err = engine
            .perform(&range_token, UiaAction::Increment)
            .expect_err("zero SmallChange must refuse");
        assert!(matches!(err, UiaError::InvalidArgument(_)), "{err:?}");
        assert!(backend.calls()[before_invalid..]
            .iter()
            .all(|call| !matches!(call.op, UiaCallOp::SetRangeValue { .. })));

        // A computed value outside the advertised range is refused, never clamped.
        let before_out_of_range = backend.calls().len();
        backend.push_response(
            "GetRangeValue",
            UiaCallResponse::Range {
                current: 10.0,
                min: 0.0,
                max: 10.0,
                small_change: 1.0,
                large_change: 5.0,
            },
        );
        let err = engine
            .perform(&range_token, UiaAction::Increment)
            .expect_err("out-of-range increment must refuse");
        assert!(matches!(err, UiaError::InvalidArgument(_)), "{err:?}");
        assert!(backend.calls()[before_out_of_range..]
            .iter()
            .all(|call| !matches!(call.op, UiaCallOp::SetRangeValue { .. })));
    }

    #[test]
    fn value_set_mismatch_keeps_provider_acceptance() {
        let mut root = root_node();
        let mut edit = button("Name");
        edit.patterns = vec![UiaPatternKind::Value];
        edit.value_read_only = Some(false);
        root.children = vec![edit];
        let (engine, backend, read) = read_one(root);
        let token = read.roots[0].children[0].id.clone();
        backend.push_response("SetValue { value: \"new\" }", UiaCallResponse::Ack);
        backend.push_response("GetValue", UiaCallResponse::Value { value: "old".into() });
        let outcome = engine
            .perform(&token, UiaAction::SetValue { value: "new".into() })
            .expect("set value");
        assert!(outcome.accepted);
        assert_eq!(
            outcome.readback,
            UiaReadback::Mismatch {
                expected: "new".into(),
                actual: "old".into()
            }
        );
    }

    #[test]
    fn password_and_protected_nodes_are_redacted_and_refuse_semantics() {
        for (password, protected) in [(true, false), (false, true)] {
            let mut root = root_node();
            let mut edit = button("Secret");
            edit.patterns = vec![
                UiaPatternKind::Value,
                UiaPatternKind::RangeValue,
                UiaPatternKind::Invoke,
                UiaPatternKind::Focus,
            ];
            edit.value = Some("hunter2".to_string());
            edit.value_read_only = Some(false);
            edit.range = Some(RawRange {
                current: 1.0,
                min: 0.0,
                max: 10.0,
                read_only: false,
            });
            edit.password = password;
            edit.protected = protected;
            root.children = vec![edit];
            let (engine, backend, read) = read_one(root);
            let ui = &read.roots[0].children[0];
            assert_eq!(ui.value, None, "value must be redacted");
            assert_eq!(ui.actions.as_deref(), Some(&[][..]));
            let token = ui.id.clone();
            for action in [
                UiaAction::Invoke,
                UiaAction::SetValue { value: "x".into() },
                UiaAction::SetRangeValue { value: 5.0 },
                UiaAction::Focus,
            ] {
                let err = engine
                    .perform(&token, action)
                    .expect_err("sensitive refused");
                assert!(matches!(err, UiaError::SensitiveTarget { .. }), "{err:?}");
            }
            assert!(matches!(engine.read_value(&token), Err(UiaError::SensitiveTarget { .. })));
            assert!(matches!(
                engine.read_range_value(&token),
                Err(UiaError::SensitiveTarget { .. })
            ));
            assert!(backend.calls().is_empty());
        }
    }

    #[test]
    fn focus_rechecks_enabled_and_keyboard_focusable() {
        let mut root = root_node();
        let mut good = button("Focusable");
        good.patterns = vec![UiaPatternKind::Focus];
        good.keyboard_focusable = Some(true);
        good.enabled = Tri::Known(true);
        let mut unknown = good.clone();
        unknown.name = Some("Unknown".into());
        unknown.keyboard_focusable = Some(false);
        let mut disabled = good.clone();
        disabled.name = Some("Disabled".into());
        disabled.enabled = Tri::Absent;
        let mut no_authority = good.clone();
        no_authority.name = Some("NoFocusPattern".into());
        no_authority.patterns = vec![];
        root.children = vec![good, unknown, disabled, no_authority];
        let (engine, backend, read) = read_one(root);
        let tokens: Vec<String> = read.roots[0]
            .children
            .iter()
            .map(|c| c.id.clone())
            .collect();

        let err = engine
            .perform(&tokens[1], UiaAction::Focus)
            .expect_err("not focusable");
        assert!(matches!(err, UiaError::NotFocusable { .. }), "{err:?}");
        let err = engine
            .perform(&tokens[2], UiaAction::Focus)
            .expect_err("unknown enabled");
        assert!(matches!(err, UiaError::NotFocusable { .. }), "{err:?}");
        let err = engine
            .perform(&tokens[3], UiaAction::Focus)
            .expect_err("missing Focus authority");
        assert!(matches!(err, UiaError::PatternUnsupported { .. }), "{err:?}");
        assert!(backend.calls().is_empty());

        let outcome = engine.perform(&tokens[0], UiaAction::Focus).expect("focus");
        assert!(outcome.accepted);
        assert_eq!(outcome.readback, UiaReadback::Verified);
        assert!(matches!(backend.calls()[0].op, UiaCallOp::Focus));
    }

    #[test]
    fn focus_readback_failure_keeps_acceptance() {
        let mut root = root_node();
        let mut good = button("Focusable");
        good.patterns = vec![UiaPatternKind::Focus];
        good.keyboard_focusable = Some(true);
        root.children = vec![good];
        let (engine, backend, read) = read_one(root);
        let token = read.roots[0].children[0].id.clone();
        backend.push_response("Focus", UiaCallResponse::Ack);
        backend.push_response("GetFocused", UiaCallResponse::Value { value: "not a bool".into() });
        let outcome = engine.perform(&token, UiaAction::Focus).expect("focus");
        assert!(outcome.accepted);
        assert!(matches!(outcome.readback, UiaReadback::Failed(_)));
    }

    #[test]
    fn scroll_reports_completed_count_before_failure() {
        let mut root = root_node();
        let mut list = button("List");
        list.patterns = vec![UiaPatternKind::Scroll];
        root.children = vec![list];
        let (engine, backend, read) = read_one(root);
        let token = read.roots[0].children[0].id.clone();
        backend.push_response(
            "Scroll { direction: Down, amount: LargeIncrement }",
            UiaCallResponse::Ack,
        );
        backend.push_response(
            "Scroll { direction: Down, amount: LargeIncrement }",
            UiaCallResponse::Ack,
        );
        backend.push_response(
            "Scroll { direction: Down, amount: LargeIncrement }",
            UiaCallResponse::Ack,
        );
        backend.push_response(
            "Scroll { direction: Down, amount: LargeIncrement }",
            UiaCallResponse::Ack,
        );
        backend.push_error(
            "Scroll { direction: Down, amount: LargeIncrement }",
            "scroll element went away",
        );
        let outcome = engine
            .perform(
                &token,
                UiaAction::Scroll {
                    direction: ScrollDirection::Down,
                    amount: ScrollAmount::LargeIncrement,
                    steps: 6,
                },
            )
            .expect("scroll returns outcome");
        assert!(outcome.accepted, "4 steps completed");
        assert_eq!(outcome.completed, Some(4));
        assert_eq!(outcome.requested, Some(6));
        assert!(outcome.detail.is_some());
        assert_eq!(backend.calls().len(), 5);
    }

    #[test]
    fn scroll_with_zero_completed_is_not_accepted() {
        let mut root = root_node();
        let mut list = button("List");
        list.patterns = vec![UiaPatternKind::Scroll];
        root.children = vec![list];
        let (engine, backend, read) = read_one(root);
        let token = read.roots[0].children[0].id.clone();
        for _ in 0..3 {
            backend.push_error("Scroll { direction: Up, amount: SmallIncrement }", "no scroll");
        }
        let outcome = engine
            .perform(
                &token,
                UiaAction::Scroll {
                    direction: ScrollDirection::Up,
                    amount: ScrollAmount::SmallIncrement,
                    steps: 3,
                },
            )
            .expect("scroll outcome");
        assert!(!outcome.accepted);
        assert_eq!(outcome.completed, Some(0));
        assert_eq!(outcome.requested, Some(3));
    }

    #[test]
    fn expand_readback_failure_keeps_acceptance_and_mismatch_is_reported() {
        let mut root = root_node();
        let mut combo = button("Combo");
        combo.patterns = vec![UiaPatternKind::ExpandCollapse];
        root.children = vec![combo];
        let (engine, backend, read) = read_one(root);
        let token = read.roots[0].children[0].id.clone();
        backend.push_response("Expand", UiaCallResponse::Ack);
        backend.push_response("GetExpandState", UiaCallResponse::Bool { value: false });
        let outcome = engine.perform(&token, UiaAction::Expand).expect("expand");
        assert!(outcome.accepted);
        assert_eq!(
            outcome.readback,
            UiaReadback::Mismatch {
                expected: "true".into(),
                actual: "false".into()
            }
        );
        backend.push_response("Collapse", UiaCallResponse::Ack);
        backend.push_error("GetExpandState", "readback unavailable");
        let outcome = engine
            .perform(&token, UiaAction::Collapse)
            .expect("collapse");
        assert!(outcome.accepted);
        assert!(matches!(outcome.readback, UiaReadback::Failed(_)));
    }

    #[test]
    fn selection_reads_and_invoke_have_authority() {
        let mut root = root_node();
        let mut item = button("Item");
        item.patterns = vec![UiaPatternKind::SelectionItem, UiaPatternKind::Invoke];
        root.children = vec![item];
        let (engine, backend, read) = read_one(root);
        let token = read.roots[0].children[0].id.clone();
        assert!(engine.read_selected(&token).expect("selected"));
        assert!(matches!(backend.calls()[0].op, UiaCallOp::GetIsSelected));
        assert!(backend.calls().iter().all(|c| !c.op.is_mutating()));
        backend.push_response("SelectItem", UiaCallResponse::Ack);
        backend.push_response("GetIsSelected", UiaCallResponse::Bool { value: true });
        let outcome = engine.perform(&token, UiaAction::Select).expect("select");
        assert!(outcome.accepted);
        assert_eq!(outcome.readback, UiaReadback::Verified);
    }

    #[test]
    fn normalize_control_type_strips_prefix() {
        assert_eq!(normalize_control_type("ControlType.Button"), "Button");
        assert_eq!(normalize_control_type("Edit"), "Edit");
        assert_eq!(normalize_control_type("  "), "Custom");
    }

    #[test]
    fn pattern_kind_round_trips_names() {
        for kind in UiaPatternKind::ALL {
            assert_eq!(UiaPatternKind::parse(kind.declared_name()), Some(kind));
            assert_eq!(UiaPatternKind::parse(kind.as_str()), Some(kind));
        }
    }

    #[test]
    fn concurrent_reads_are_serialised_by_look_store_lock() {
        let mut root = root_node();
        root.children = vec![button("Concurrent")];
        let backend = FakeBackend::with_raw(raw_with(root), 1);
        let engine = Arc::new(UiaEngine::new(backend));
        let counter = Arc::new(AtomicU64::new(0));
        let mut handles = Vec::new();
        for _ in 0..4 {
            let engine = engine.clone();
            let counter = counter.clone();
            handles.push(std::thread::spawn(move || {
                let read = engine
                    .read_tree(&target(), TreeLimits::default())
                    .expect("concurrent read");
                assert!(engine.resolve_token(&read.roots[0].children[0].id).is_ok());
                counter.fetch_add(1, Ordering::SeqCst);
            }));
        }
        for handle in handles {
            handle.join().expect("thread");
        }
        assert_eq!(counter.load(Ordering::SeqCst), 4);
        assert_eq!(engine.look_count().expect("count"), 4);
    }
}
