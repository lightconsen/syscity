//! Observation binding, preflight and mutation-epoch tracking.
//!
//! Every mutating desktop action is dispatched against a screen the caller
//! observed at some earlier moment. This module records what that observation
//! was bound to (display, window, process generation, focus, capture time) and
//! re-checks the live desktop before dispatch. A refusal is a structured fact
//! — code, recovery, occluder, current app — not an `Unknown` that the action
//! ladder silently ignores.
//!
//! The evaluation here is pure so it runs on every host platform without an X
//! server or accessibility bus. Platform adapters supply [`PreflightFacts`].
//!
//! Refusal codes are stable strings, serialized into evidence and checkpoint
//! metadata:
//!
//! - `stale_observation` / `display_changed` / `session_reconnected`
//! - `window_missing` / `minimized` / `occluded` / `focus_changed`
//! - `geometry_changed` / `provider_unavailable` / `text_unmappable`
//! - `protected_control` / `allowlist_unresolved`

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::types::{Occluder, Point, Rect};
use crate::{ActionTarget, DesktopAction};

pub const STALE_OBSERVATION: &str = "stale_observation";
pub const DISPLAY_CHANGED: &str = "display_changed";
pub const SESSION_RECONNECTED: &str = "session_reconnected";
pub const WINDOW_MISSING: &str = "window_missing";
pub const MINIMIZED: &str = "minimized";
pub const OCCLUDED: &str = "occluded";
pub const FOCUS_CHANGED: &str = "focus_changed";
pub const GEOMETRY_CHANGED: &str = "geometry_changed";
pub const PROVIDER_UNAVAILABLE: &str = "provider_unavailable";
pub const TEXT_UNMAPPABLE: &str = "text_unmappable";
pub const PROTECTED_CONTROL: &str = "protected_control";
pub const ALLOWLIST_UNRESOLVED: &str = "allowlist_unresolved";

/// Whether native preflight refusals are enforced before dispatch.
///
/// Disabled only by the explicit `SYSCITY_LINUX_NATIVE_PREFLIGHT=0` switch,
/// which turns the verdict into a loud diagnostic instead of a gate.
pub fn native_preflight_enforced() -> bool {
    match std::env::var("SYSCITY_LINUX_NATIVE_PREFLIGHT") {
        Ok(v) => !matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false" | "no" | "off"),
        Err(_) => true,
    }
}

/// All refusal codes, for diagnostics and tests.
pub const REFUSAL_CODES: &[&str] = &[
    STALE_OBSERVATION,
    DISPLAY_CHANGED,
    SESSION_RECONNECTED,
    WINDOW_MISSING,
    MINIMIZED,
    OCCLUDED,
    FOCUS_CHANGED,
    GEOMETRY_CHANGED,
    PROVIDER_UNAVAILABLE,
    TEXT_UNMAPPABLE,
    PROTECTED_CONTROL,
    ALLOWLIST_UNRESOLVED,
];

/// The concrete observation an action is bound to.
///
/// Stored in session/checkpoint metadata and compared against a fresh probe
/// before dispatch. All fields are optional or defaulted so old checkpoints
/// and replay traces deserialize.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ObservationBinding {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_id: Option<u64>,
    #[serde(default)]
    pub observation_seq: u64,
    #[serde(default)]
    pub backend: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_generation: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_bounds: Option<Rect>,
    #[serde(default = "default_scale")]
    pub display_scale: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_pid: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process_generation: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_window: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focus_window: Option<String>,
    #[serde(default)]
    pub captured_at_ms: u64,
    #[serde(default)]
    pub coordinate_space_known: bool,
    /// Bounds of the window this observation was bound to, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_bounds: Option<Rect>,
    /// Bounds of the element the action targets, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_bounds: Option<Rect>,
}

fn default_scale() -> f64 {
    1.0
}

impl Default for ObservationBinding {
    fn default() -> Self {
        Self {
            snapshot_id: None,
            observation_seq: 0,
            backend: String::new(),
            session_generation: None,
            display_id: None,
            display_bounds: None,
            display_scale: 1.0,
            window_id: None,
            app_pid: None,
            process_generation: None,
            app_name: None,
            active_window: None,
            focus_window: None,
            captured_at_ms: 0,
            coordinate_space_known: false,
            window_bounds: None,
            target_bounds: None,
        }
    }
}

impl ObservationBinding {
    /// Current wall-clock time in milliseconds since the Unix epoch.
    pub fn now_ms() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }

    /// A binding with the minimum identity fields for a backend.
    pub fn new(backend: impl Into<String>) -> Self {
        Self {
            backend: backend.into(),
            captured_at_ms: Self::now_ms(),
            display_scale: 1.0,
            ..Self::default()
        }
    }

    pub fn with_display(mut self, display_id: impl Into<String>, bounds: Rect, scale: f64) -> Self {
        self.display_id = Some(display_id.into());
        self.display_bounds = Some(bounds);
        self.display_scale = if scale > 0.0 { scale } else { 1.0 };
        self.coordinate_space_known = true;
        self
    }

    pub fn with_window(
        mut self,
        window_id: impl Into<String>,
        bounds: Option<Rect>,
        app_name: Option<String>,
        app_pid: Option<i32>,
        process_generation: Option<u64>,
    ) -> Self {
        self.window_id = Some(window_id.into());
        self.window_bounds = bounds;
        self.app_name = app_name;
        self.app_pid = app_pid;
        self.process_generation = process_generation;
        self
    }

    pub fn with_generation(mut self, session_generation: u64) -> Self {
        self.session_generation = Some(session_generation);
        self
    }

    pub fn with_active_focus(
        mut self,
        active_window: Option<String>,
        focus_window: Option<String>,
    ) -> Self {
        self.active_window = active_window;
        self.focus_window = focus_window;
        self
    }

    pub fn with_target_bounds(mut self, bounds: Option<Rect>) -> Self {
        self.target_bounds = bounds;
        self
    }
}

/// A preflight question, asked immediately before dispatch.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PreflightRequest {
    pub action: DesktopAction,
    #[serde(default)]
    pub target: Option<ActionTarget>,
    #[serde(default)]
    pub binding: Option<ObservationBinding>,
    #[serde(default)]
    pub expected_epoch: u64,
}

impl PreflightRequest {
    pub fn new(action: DesktopAction, expected_epoch: u64) -> Self {
        Self {
            action,
            target: None,
            binding: None,
            expected_epoch,
        }
    }

    pub fn with_target(mut self, target: Option<ActionTarget>) -> Self {
        self.target = target;
        self
    }

    pub fn with_binding(mut self, binding: Option<ObservationBinding>) -> Self {
        self.binding = binding;
        self
    }
}

/// Answer to a preflight question.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "verdict", rename_all = "snake_case")]
pub enum PreflightVerdict {
    Proceed,
    Refused(PreflightRefusal),
}

impl PreflightVerdict {
    pub fn is_proceed(&self) -> bool {
        matches!(self, Self::Proceed)
    }

    pub fn refusal(&self) -> Option<&PreflightRefusal> {
        match self {
            Self::Refused(refusal) => Some(refusal),
            Self::Proceed => None,
        }
    }
}

/// Why an action may not be dispatched.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreflightRefusal {
    pub code: String,
    pub recovery: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub occluder: Option<Occluder>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_app: Option<String>,
}

impl PreflightRefusal {
    pub fn new(code: impl Into<String>, recovery: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            recovery: recovery.into(),
            occluder: None,
            current_app: None,
        }
    }

    pub fn with_occluder(mut self, occluder: Occluder) -> Self {
        self.occluder = Some(occluder);
        self
    }

    pub fn with_current_app(mut self, app: Option<String>) -> Self {
        self.current_app = app;
        self
    }

    /// Default recovery sentence for a refusal code.
    pub fn recovery_for(code: &str) -> &'static str {
        match code {
            STALE_OBSERVATION => "re-observe the screen and resolve the target again before acting",
            DISPLAY_CHANGED => {
                "the display layout changed since the observation; re-observe and re-plan"
            }
            SESSION_RECONNECTED => {
                "the desktop session reconnected; re-observe the new session before acting"
            }
            WINDOW_MISSING => {
                "the window the observation was bound to is gone or belongs to a new process; \
                 re-observe and target the current window"
            }
            MINIMIZED => "the target window is minimized; restore it or choose a visible window",
            OCCLUDED => {
                "another window is in the way; dismiss or move it, re-observe and target again"
            }
            FOCUS_CHANGED => {
                "focus changed since the observation; re-observe before sending keys or text"
            }
            GEOMETRY_CHANGED => {
                "the target moved or resized since the observation; re-observe and re-plan"
            }
            PROVIDER_UNAVAILABLE => {
                "the native desktop provider is unavailable; restore the session or use the \
                 documented legacy fallback"
            }
            TEXT_UNMAPPABLE => {
                "the text contains characters the current X11 keyboard map cannot produce; \
                 change the layout or paste instead"
            }
            PROTECTED_CONTROL => {
                "the target is a protected password/credential control; it cannot be written \
                 or read through automation"
            }
            ALLOWLIST_UNRESOLVED => {
                "the receiving application could not be established for the allowlist; make the \
                 target explicit or resolve the allowlist failure first"
            }
            _ => "re-observe the screen and re-plan the action",
        }
    }

    pub fn for_code(code: &str) -> Self {
        Self::new(code, Self::recovery_for(code))
    }
}

/// A top-level window as observed by the native provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct LiveWindow {
    /// Opaque provider window id (`x11:0x...`, accessible-id, window token).
    pub id: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub app_name: Option<String>,
    #[serde(default)]
    pub app_pid: Option<i32>,
    #[serde(default)]
    pub process_generation: Option<u64>,
    #[serde(default)]
    pub bounds: Option<Rect>,
    #[serde(default)]
    pub mapped: bool,
    #[serde(default)]
    pub minimized: bool,
    #[serde(default)]
    pub override_redirect: bool,
    #[serde(default)]
    pub input_shaped: bool,
}

impl LiveWindow {
    /// Whether this window can receive a pointer event at `point`.
    pub fn receives_at(&self, point: Point) -> bool {
        self.mapped
            && !self.minimized
            && self
                .bounds
                .map(|bounds| bounds.contains(point.x, point.y))
                .unwrap_or(false)
    }

    /// An occluder description for refusal evidence.
    pub fn as_occluder(&self) -> Occluder {
        let role = self
            .role
            .clone()
            .or_else(|| self.app_name.clone())
            .unwrap_or_else(|| "window".to_string());
        let label = self.title.clone().or_else(|| self.app_name.clone());
        let mut occluder = Occluder::new(role, label);
        if let Some(bounds) = self.bounds {
            occluder = occluder.with_bounds(bounds);
        }
        occluder
    }

    pub fn matches_binding(&self, binding: &ObservationBinding) -> bool {
        if let Some(window_id) = binding.window_id.as_deref() {
            if self.id == window_id {
                return true;
            }
        }
        if let (Some(pid), Some(bound_pid)) = (self.app_pid, binding.app_pid) {
            if pid == bound_pid {
                return true;
            }
        }
        false
    }
}

/// Live facts a platform supplies for [`evaluate_preflight`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct PreflightFacts {
    pub provider_available: bool,
    #[serde(default)]
    pub provider_reason: Option<String>,
    /// Current live binding, with up-to-date live values.
    #[serde(default)]
    pub current_binding: Option<ObservationBinding>,
    #[serde(default)]
    pub current_epoch: u64,
    /// Windows in bottom-to-top stacking order; the last match is topmost.
    #[serde(default)]
    pub windows: Vec<LiveWindow>,
    /// Whether `windows` is the complete set of top-level clients.
    #[serde(default)]
    pub windows_complete: bool,
    /// Whether the target text can be produced by the current keymap.
    /// `None` means it was not established and is treated as unmappable.
    #[serde(default)]
    pub text_mappable: Option<bool>,
}

impl PreflightFacts {
    /// Build facts from live windows plus the provider's state.
    pub fn new(current_binding: ObservationBinding, windows: Vec<LiveWindow>) -> Self {
        Self {
            provider_available: true,
            provider_reason: None,
            current_binding: Some(current_binding),
            current_epoch: 0,
            windows,
            windows_complete: true,
            text_mappable: None,
        }
    }

    pub fn unavailable(reason: impl Into<String>) -> Self {
        Self {
            provider_available: false,
            provider_reason: Some(reason.into()),
            ..Self::default()
        }
    }

    pub fn with_epoch(mut self, epoch: u64) -> Self {
        self.current_epoch = epoch;
        self
    }

    pub fn with_text_mappable(mut self, mappable: Option<bool>) -> Self {
        self.text_mappable = mappable;
        self
    }

    /// The topmost visible window at `point`.
    pub fn topmost_at(&self, point: Point) -> Option<&LiveWindow> {
        self.windows.iter().rev().find(|w| w.receives_at(point))
    }

    fn find_bound<'a>(&'a self, binding: &ObservationBinding) -> Option<&'a LiveWindow> {
        if let Some(id) = binding.window_id.as_deref() {
            if let Some(w) = self.windows.iter().find(|w| w.id == id) {
                return Some(w);
            }
        }
        if let Some(pid) = binding.app_pid {
            if let Some(w) = self.windows.iter().rev().find(|w| w.app_pid == Some(pid)) {
                return Some(w);
            }
        }
        if let Some(active) = binding.active_window.as_deref() {
            return self.windows.iter().rev().find(|w| w.id == active);
        }
        None
    }
}

/// The point an action will aim at, when one can be determined.
pub fn action_point(req: &PreflightRequest) -> Option<Point> {
    if let Some(point) = req.target.as_ref().and_then(|t| {
        t.point.or_else(|| {
            t.element.as_ref().and_then(|e| {
                e.center.or_else(|| {
                    e.bounds
                        .map(|b| Point::new(b.x + b.width as i32 / 2, b.y + b.height as i32 / 2))
                })
            })
        })
    }) {
        return Some(point);
    }
    match &req.action {
        DesktopAction::Click { target, .. }
        | DesktopAction::DoubleClick { target, .. }
        | DesktopAction::Hover { target }
        | DesktopAction::Scroll { target, .. } => coordinate_point(target),
        DesktopAction::Drag { from, .. } => coordinate_point(from),
        DesktopAction::PointerMove { to } => Some(*to),
        DesktopAction::Type { target: Some(target), .. } => coordinate_point(target),
        _ => req.binding.as_ref().and_then(|b| {
            b.target_bounds.map(|rect| {
                Point::new(rect.x + rect.width as i32 / 2, rect.y + rect.height as i32 / 2)
            })
        }),
    }
}

fn coordinate_point(target: &crate::ClickTarget) -> Option<Point> {
    match target {
        crate::ClickTarget::Coordinate(point) => Some(*point),
        _ => None,
    }
}

pub fn text_to_validate(action: &DesktopAction) -> Option<&str> {
    match action {
        DesktopAction::Type { text, .. } => Some(text.as_str()),
        DesktopAction::ClipboardSet { text } => Some(text.as_str()),
        _ => None,
    }
}

fn is_focus_sensitive(action: &DesktopAction) -> bool {
    matches!(
        action,
        DesktopAction::KeyPress { .. } | DesktopAction::Type { target: None, .. }
    )
}

fn is_window_activation(action: &DesktopAction) -> bool {
    matches!(action, DesktopAction::ActivateWindow { .. })
}

fn is_window_management_action(action: &DesktopAction) -> bool {
    matches!(
        action,
        DesktopAction::ListWindows
            | DesktopAction::GetWindowGeometry { .. }
            | DesktopAction::ActivateWindow { .. }
            | DesktopAction::CloseWindow { .. }
            | DesktopAction::MoveWindow { .. }
            | DesktopAction::ResizeWindow { .. }
            | DesktopAction::MinimizeWindow { .. }
            | DesktopAction::MaximizeWindow { .. }
    )
}

/// Decide whether `req` may proceed against `facts`.
///
/// Pure and deterministic; tests in this module cover every refusal code.
pub fn evaluate_preflight(req: &PreflightRequest, facts: &PreflightFacts) -> PreflightVerdict {
    if !facts.provider_available {
        let mut refusal = PreflightRefusal::for_code(PROVIDER_UNAVAILABLE);
        if let Some(reason) = facts.provider_reason.as_deref() {
            refusal.recovery = format!("{} ({reason})", refusal.recovery);
        }
        return PreflightVerdict::Refused(refusal);
    }

    let Some(bound) = req.binding.as_ref() else {
        return PreflightVerdict::Refused(PreflightRefusal::for_code(STALE_OBSERVATION));
    };
    let Some(current) = facts.current_binding.as_ref() else {
        return PreflightVerdict::Refused(PreflightRefusal::for_code(STALE_OBSERVATION));
    };

    if req.expected_epoch != facts.current_epoch {
        return PreflightVerdict::Refused(PreflightRefusal::for_code(STALE_OBSERVATION));
    }

    if bound.session_generation.is_some() && bound.session_generation != current.session_generation
    {
        return PreflightVerdict::Refused(PreflightRefusal::for_code(SESSION_RECONNECTED));
    }

    if bound.display_id != current.display_id
        || bound.display_bounds != current.display_bounds
        || (bound.display_scale - current.display_scale).abs() > 1e-9
    {
        let mut refusal = PreflightRefusal::for_code(DISPLAY_CHANGED);
        refusal.current_app = current.app_name.clone();
        return PreflightVerdict::Refused(refusal);
    }

    if bound.observation_seq != 0
        && current.observation_seq != 0
        && bound.observation_seq != current.observation_seq
    {
        return PreflightVerdict::Refused(PreflightRefusal::for_code(STALE_OBSERVATION));
    }

    if req
        .target
        .as_ref()
        .and_then(|t| t.element.as_ref())
        .map(|e| e.protected)
        .unwrap_or(false)
    {
        return PreflightVerdict::Refused(PreflightRefusal::for_code(PROTECTED_CONTROL));
    }

    if let Some(text) = text_to_validate(&req.action) {
        if !text.is_empty() && facts.text_mappable != Some(true) {
            return PreflightVerdict::Refused(PreflightRefusal::for_code(TEXT_UNMAPPABLE));
        }
    }

    let bound_window = facts.find_bound(bound);
    let has_window_identity = bound.window_id.is_some()
        || bound.app_pid.is_some()
        || bound.active_window.is_some()
        || bound.window_bounds.is_some();
    if has_window_identity && bound_window.is_none() && facts.windows_complete {
        let mut refusal = PreflightRefusal::for_code(WINDOW_MISSING);
        refusal.current_app = current.app_name.clone();
        return PreflightVerdict::Refused(refusal);
    }

    if let Some(window) = bound_window {
        if let Some(bound_pid) = bound.app_pid {
            if window.app_pid != Some(bound_pid) {
                return PreflightVerdict::Refused(PreflightRefusal::for_code(WINDOW_MISSING));
            }
        }
        if let Some(bound_gen) = bound.process_generation {
            if window.process_generation != Some(bound_gen) {
                return PreflightVerdict::Refused(PreflightRefusal::for_code(WINDOW_MISSING));
            }
        }
        // Activation requests the window manager to restore/map the window
        // before focusing it, so minimized/unmapped windows and their prior
        // geometry are valid targets for that one operation. Every other
        // window mutation needs the live window visible and unchanged.
        if !is_window_activation(&req.action) {
            if window.minimized {
                return PreflightVerdict::Refused(PreflightRefusal::for_code(MINIMIZED));
            }
            if !window.mapped {
                return PreflightVerdict::Refused(PreflightRefusal::for_code(MINIMIZED));
            }
            if let Some(bound_bounds) = bound.window_bounds {
                match window.bounds {
                    Some(live) if live == bound_bounds => {}
                    _ => {
                        return PreflightVerdict::Refused(PreflightRefusal::for_code(
                            GEOMETRY_CHANGED,
                        ))
                    }
                }
            }
        }
    }

    // Occlusion: a point aimed at inside a bound window must reach that
    // window's topmost client, not a different one stacked above it. EWMH
    // window-management actions address a window as a whole, not a point,
    // so another window covering it does not refuse the operation.
    if !is_window_management_action(&req.action) {
        if let Some(point) = action_point(req) {
            let intended_in_bounds = bound
                .window_bounds
                .map(|b| b.contains(point.x, point.y))
                .unwrap_or(false);
            let element_target = req
                .target
                .as_ref()
                .map(|t| t.element.is_some())
                .unwrap_or(false);
            let check = element_target || intended_in_bounds;
            if check && facts.windows_complete {
                match (facts.topmost_at(point), bound_window) {
                    (Some(top), Some(bound_window)) => {
                        if !same_window(top, bound_window) {
                            let refusal = PreflightRefusal::for_code(OCCLUDED)
                                .with_occluder(top.as_occluder())
                                .with_current_app(top.app_name.clone());
                            return PreflightVerdict::Refused(refusal);
                        }
                    }
                    (None, Some(_)) => {
                        let occluder = Occluder::new("desktop", None);
                        let refusal = PreflightRefusal::for_code(OCCLUDED)
                            .with_occluder(occluder)
                            .with_current_app(current.app_name.clone());
                        return PreflightVerdict::Refused(refusal);
                    }
                    _ => {}
                }
            }
        }
    }

    if is_focus_sensitive(&req.action) {
        let active_changed = match (&bound.active_window, &current.active_window) {
            (Some(a), Some(b)) => a != b,
            (Some(_), None) => true,
            _ => false,
        };
        let focus_changed = match (&bound.focus_window, &current.focus_window) {
            (Some(a), Some(b)) => a != b,
            (Some(_), None) => true,
            _ => false,
        };
        if active_changed || focus_changed {
            let mut refusal = PreflightRefusal::for_code(FOCUS_CHANGED);
            refusal.current_app = current.app_name.clone();
            return PreflightVerdict::Refused(refusal);
        }
    }

    PreflightVerdict::Proceed
}

fn same_window(a: &LiveWindow, b: &LiveWindow) -> bool {
    if a.id == b.id {
        return true;
    }
    match (a.app_pid, b.app_pid) {
        (Some(pa), Some(pb)) => pa == pb && a.process_generation == b.process_generation,
        _ => false,
    }
}

/// Per-adapter tracker for observation sequence, mutation epoch and pending
/// input cleanup.
///
/// The tracker is synchronous (short critical sections only) so it can be
/// shared with blocking X11/worker threads without holding a lock across an
/// await.
#[derive(Debug, Default)]
pub struct ObservationTracker {
    inner: RwLock<TrackerState>,
    next_seq: AtomicU64,
}

#[derive(Debug, Clone, Default)]
struct TrackerState {
    seq: u64,
    epoch: u64,
    binding: Option<ObservationBinding>,
    pending_cleanup: Option<String>,
    last_backend: Option<String>,
}

/// Snapshot of tracker state for diagnostics/checkpoints.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct TrackerSnapshot {
    pub observation_seq: u64,
    pub mutation_epoch: u64,
    pub pending_cleanup: Option<String>,
    pub input_ready: bool,
    pub binding: Option<ObservationBinding>,
}

impl ObservationTracker {
    pub fn new() -> Self {
        Self::default()
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, TrackerState> {
        self.inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn write(&self) -> std::sync::RwLockWriteGuard<'_, TrackerState> {
        self.inner
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Record a fresh observation, assigning the next sequence number.
    pub fn record_observation(&self, mut binding: ObservationBinding) -> ObservationBinding {
        let seq = self.next_seq.fetch_add(1, Ordering::SeqCst) + 1;
        binding.observation_seq = seq;
        if binding.captured_at_ms == 0 {
            binding.captured_at_ms = ObservationBinding::now_ms();
        }
        let mut state = self.write();
        state.seq = seq;
        state.last_backend = Some(binding.backend.clone());
        // A new observation does not cancel pending cleanup: held input can
        // outlive any screen read until the cleanup is confirmed.
        state.binding = Some(binding.clone());
        binding
    }

    /// Current observation sequence number.
    pub fn seq(&self) -> u64 {
        self.read().seq
    }

    /// Current mutation epoch.
    pub fn epoch(&self) -> u64 {
        self.read().epoch
    }

    /// Increment the mutation epoch after a dispatch that may have changed
    /// the screen or desktop state. Returns the new epoch.
    pub fn bump_epoch(&self) -> u64 {
        let mut state = self.write();
        state.epoch = state.epoch.saturating_add(1);
        state.epoch
    }

    pub fn binding(&self) -> Option<ObservationBinding> {
        self.read().binding.clone()
    }

    /// The backend most recently observed.
    pub fn last_backend(&self) -> Option<String> {
        self.read().last_backend.clone()
    }

    /// Mark that an input dispatch may have left held keys/buttons and has
    /// not yet been cleaned up.
    pub fn note_pending_cleanup(&self, reason: impl Into<String>) {
        self.write().pending_cleanup = Some(reason.into());
    }

    /// Confirm that cleanup completed; clears pending state and returns the
    /// previous reason when one existed.
    pub fn confirm_cleanup(&self) -> Option<String> {
        self.write().pending_cleanup.take()
    }

    /// Whether new input may be dispatched. Pending cleanup blocks input
    /// until explicitly confirmed.
    pub fn input_ready(&self) -> bool {
        self.read().pending_cleanup.is_none()
    }

    /// Pending cleanup reason, if any.
    pub fn pending_cleanup(&self) -> Option<String> {
        self.read().pending_cleanup.clone()
    }

    pub fn snapshot(&self) -> TrackerSnapshot {
        let state = self.read();
        TrackerSnapshot {
            observation_seq: state.seq,
            mutation_epoch: state.epoch,
            pending_cleanup: state.pending_cleanup.clone(),
            input_ready: state.pending_cleanup.is_none(),
            binding: state.binding.clone(),
        }
    }

    /// Restore checkpoint state into a fresh tracker (used when resuming a
    /// run). The observation binding is kept for comparison, while pending
    /// cleanup remains a block until confirmed.
    pub fn restore(&self, snapshot: &TrackerSnapshot) {
        let mut state = self.write();
        state.seq = state.seq.max(snapshot.observation_seq);
        state.epoch = state.epoch.max(snapshot.mutation_epoch);
        state.binding = snapshot.binding.clone();
        state.pending_cleanup = snapshot.pending_cleanup.clone();
        self.next_seq
            .fetch_max(snapshot.observation_seq, Ordering::SeqCst);
    }
}

/// Shared tracker handle used by adapters and sessions.
pub type SharedObservationTracker = Arc<ObservationTracker>;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{ClickTarget, MouseButton};
    use crate::{ResolvedElement, Tri};

    fn rect(x: i32, y: i32, w: u32, h: u32) -> Rect {
        Rect::new(x, y, w, h)
    }

    fn binding() -> ObservationBinding {
        ObservationBinding::new("x11_native")
            .with_display("x11:screen:0", rect(0, 0, 1920, 1080), 1.0)
            .with_window(
                "x11:0x100",
                Some(rect(100, 100, 800, 600)),
                Some("Firefox".into()),
                Some(42),
                Some(777),
            )
            .with_generation(3)
            .with_active_focus(Some("x11:0x100".into()), Some("x11:0x100".into()))
            .with_target_bounds(Some(rect(200, 200, 100, 40)))
    }

    fn window(id: &str, pid: i32, gen: u64, bounds: Rect) -> LiveWindow {
        LiveWindow {
            id: id.into(),
            title: Some("Window".into()),
            role: Some("window".into()),
            app_name: Some("Firefox".into()),
            app_pid: Some(pid),
            process_generation: Some(gen),
            bounds: Some(bounds),
            mapped: true,
            minimized: false,
            override_redirect: false,
            input_shaped: true,
        }
    }

    fn facts(windows: Vec<LiveWindow>) -> PreflightFacts {
        let mut current = binding();
        current.observation_seq = 1;
        let mut f = PreflightFacts::new(current, windows);
        f.current_binding.as_mut().unwrap().observation_seq = 1;
        f.current_epoch = 7;
        f.text_mappable = Some(true);
        f
    }

    fn req() -> PreflightRequest {
        PreflightRequest {
            action: DesktopAction::Click {
                target: ClickTarget::Coordinate(Point::new(250, 220)),
                button: MouseButton::Left,
            },
            target: None,
            binding: Some({
                let mut b = binding();
                b.observation_seq = 1;
                b
            }),
            expected_epoch: 7,
        }
    }

    #[test]
    fn clean_observation_proceeds() {
        let f = facts(vec![window("x11:0x100", 42, 777, rect(100, 100, 800, 600))]);
        assert_eq!(evaluate_preflight(&req(), &f), PreflightVerdict::Proceed);
    }

    #[test]
    fn provider_unavailable_is_refused() {
        let f = PreflightFacts::unavailable("no dbus");
        let verdict = evaluate_preflight(&req(), &f);
        assert_eq!(verdict.refusal().unwrap().code, PROVIDER_UNAVAILABLE);
        assert!(verdict.refusal().unwrap().recovery.contains("no dbus"));
    }

    #[test]
    fn missing_binding_is_stale() {
        let mut r = req();
        r.binding = None;
        let f = facts(vec![window("x11:0x100", 42, 777, rect(100, 100, 800, 600))]);
        assert_eq!(evaluate_preflight(&r, &f).refusal().unwrap().code, STALE_OBSERVATION);
    }

    #[test]
    fn epoch_mismatch_is_stale() {
        let mut r = req();
        r.expected_epoch = 6;
        let f = facts(vec![window("x11:0x100", 42, 777, rect(100, 100, 800, 600))]);
        assert_eq!(evaluate_preflight(&r, &f).refusal().unwrap().code, STALE_OBSERVATION);
    }

    #[test]
    fn observation_sequence_mismatch_is_stale() {
        let mut r = req();
        r.binding.as_mut().unwrap().observation_seq = 1;
        let mut f = facts(vec![window("x11:0x100", 42, 777, rect(100, 100, 800, 600))]);
        f.current_binding.as_mut().unwrap().observation_seq = 2;
        assert_eq!(evaluate_preflight(&r, &f).refusal().unwrap().code, STALE_OBSERVATION);
    }

    #[test]
    fn session_generation_change_is_reconnected() {
        let f = facts(vec![window("x11:0x100", 42, 777, rect(100, 100, 800, 600))]);
        let mut f = f;
        f.current_binding.as_mut().unwrap().session_generation = Some(4);
        assert_eq!(evaluate_preflight(&req(), &f).refusal().unwrap().code, SESSION_RECONNECTED);
    }

    #[test]
    fn display_bounds_change_is_display_changed() {
        let mut f = facts(vec![window("x11:0x100", 42, 777, rect(100, 100, 800, 600))]);
        f.current_binding.as_mut().unwrap().display_bounds = Some(rect(-1920, 0, 3840, 1080));
        assert_eq!(evaluate_preflight(&req(), &f).refusal().unwrap().code, DISPLAY_CHANGED);
    }

    #[test]
    fn display_scale_change_is_display_changed() {
        let mut f = facts(vec![window("x11:0x100", 42, 777, rect(100, 100, 800, 600))]);
        f.current_binding.as_mut().unwrap().display_scale = 2.0;
        assert_eq!(evaluate_preflight(&req(), &f).refusal().unwrap().code, DISPLAY_CHANGED);
    }

    #[test]
    fn missing_window_is_refused() {
        let f = facts(vec![window("x11:0x999", 99, 1, rect(0, 0, 500, 500))]);
        assert_eq!(evaluate_preflight(&req(), &f).refusal().unwrap().code, WINDOW_MISSING);
    }

    #[test]
    fn pid_reuse_by_new_process_generation_is_refused() {
        let f = facts(vec![window("x11:0x100", 42, 778, rect(100, 100, 800, 600))]);
        assert_eq!(evaluate_preflight(&req(), &f).refusal().unwrap().code, WINDOW_MISSING);
    }

    #[test]
    fn minimized_window_is_refused() {
        let mut w = window("x11:0x100", 42, 777, rect(100, 100, 800, 600));
        w.minimized = true;
        let f = facts(vec![w]);
        assert_eq!(evaluate_preflight(&req(), &f).refusal().unwrap().code, MINIMIZED);
    }

    #[test]
    fn window_activation_allows_minimized_or_unmapped_target() {
        let mut w = window("x11:0x100", 42, 777, rect(100, 100, 800, 600));
        w.minimized = true;
        let f = facts(vec![w]);
        let mut activation = req();
        activation.action = DesktopAction::ActivateWindow { title_pattern: "Window".into() };
        assert_eq!(evaluate_preflight(&activation, &f), PreflightVerdict::Proceed);

        let mut w = window("x11:0x100", 42, 777, rect(100, 100, 800, 600));
        w.mapped = false;
        let f = facts(vec![w]);
        assert_eq!(evaluate_preflight(&activation, &f), PreflightVerdict::Proceed);

        // Other window mutations still refuse a minimized target.
        let mut close = req();
        close.action = DesktopAction::CloseWindow { title_pattern: "Window".into() };
        let mut w = window("x11:0x100", 42, 777, rect(100, 100, 800, 600));
        w.minimized = true;
        let f = facts(vec![w]);
        assert_eq!(evaluate_preflight(&close, &f).refusal().unwrap().code, MINIMIZED);
    }

    #[test]
    fn moved_window_is_geometry_changed() {
        let f = facts(vec![window("x11:0x100", 42, 777, rect(120, 100, 800, 600))]);
        assert_eq!(evaluate_preflight(&req(), &f).refusal().unwrap().code, GEOMETRY_CHANGED);
    }

    #[test]
    fn covering_window_is_occluded_with_occluder() {
        let mut popup = window("x11:0x200", 99, 1, rect(180, 180, 300, 200));
        popup.app_name = Some("Dialog".into());
        popup.title = Some("Save changes?".into());
        let f = facts(vec![
            window("x11:0x100", 42, 777, rect(100, 100, 800, 600)),
            popup,
        ]);
        let verdict = evaluate_preflight(&req(), &f);
        let refusal = verdict.refusal().unwrap();
        assert_eq!(refusal.code, OCCLUDED);
        assert_eq!(refusal.current_app.as_deref(), Some("Dialog"));
        let occ = refusal.occluder.as_ref().unwrap();
        assert_eq!(occ.label.as_deref(), Some("Save changes?"));
        assert_eq!(occ.bounds, Some(rect(180, 180, 300, 200)));
    }

    #[test]
    fn focus_change_refuses_blind_typing_and_keys() {
        let mut f = facts(vec![window("x11:0x100", 42, 777, rect(100, 100, 800, 600))]);
        f.current_binding.as_mut().unwrap().active_window = Some("x11:0x300".into());
        let mut type_req = req();
        type_req.action = DesktopAction::Type {
            text: "hello".into(),
            target: None,
        };
        assert_eq!(evaluate_preflight(&type_req, &f).refusal().unwrap().code, FOCUS_CHANGED);
        let mut key_req = req();
        key_req.action = DesktopAction::KeyPress {
            keys: vec!["ctrl".into(), "c".into()],
        };
        assert_eq!(evaluate_preflight(&key_req, &f).refusal().unwrap().code, FOCUS_CHANGED);
    }

    #[test]
    fn text_must_be_verified_mappable() {
        let mut text_req = req();
        text_req.action = DesktopAction::Type {
            text: "café".into(),
            target: None,
        };
        let mut f = facts(vec![window("x11:0x100", 42, 777, rect(100, 100, 800, 600))]);
        f.text_mappable = Some(false);
        assert_eq!(evaluate_preflight(&text_req, &f).refusal().unwrap().code, TEXT_UNMAPPABLE);
        f.text_mappable = None;
        assert_eq!(evaluate_preflight(&text_req, &f).refusal().unwrap().code, TEXT_UNMAPPABLE);
        f.text_mappable = Some(true);
        assert!(evaluate_preflight(&text_req, &f).is_proceed());
    }

    #[test]
    fn protected_translation_refuses_before_dispatch() {
        let mut r = req();
        r.target = Some(ActionTarget {
            point: Some(Point::new(250, 220)),
            element: Some(ResolvedElement {
                id: "pw".into(),
                role: "password_text".into(),
                label: Some("Password".into()),
                center: Some(Point::new(250, 220)),
                bounds: Some(rect(200, 200, 100, 40)),
                path: vec![0],
                actions: None,
                enabled: Tri::Known(true),
                protected: true,
            }),
            app: Some("Firefox".into()),
            snapshot: None,
        });
        let f = facts(vec![window("x11:0x100", 42, 777, rect(100, 100, 800, 600))]);
        assert_eq!(evaluate_preflight(&r, &f).refusal().unwrap().code, PROTECTED_CONTROL);
    }

    #[test]
    fn tracker_assigns_sequence_and_blocks_input_until_cleanup() {
        let tracker = ObservationTracker::new();
        let first = tracker.record_observation(ObservationBinding::new("x11_native"));
        assert_eq!(first.observation_seq, 1);
        let second = tracker.record_observation(ObservationBinding::new("x11_native"));
        assert_eq!(second.observation_seq, 2);
        assert!(tracker.input_ready());
        tracker.bump_epoch();
        assert_eq!(tracker.epoch(), 1);
        tracker.note_pending_cleanup("drag button still down");
        assert!(!tracker.input_ready());
        assert_eq!(tracker.epoch(), 1);
        let snap = tracker.snapshot();
        assert!(!snap.input_ready);
        assert_eq!(snap.pending_cleanup.as_deref(), Some("drag button still down"));
        let restored = ObservationTracker::new();
        restored.restore(&snap);
        assert_eq!(restored.epoch(), 1);
        assert_eq!(restored.seq(), 2);
        assert!(!restored.input_ready());
        assert_eq!(restored.confirm_cleanup().as_deref(), Some("drag button still down"));
        assert!(restored.input_ready());
    }

    #[test]
    fn binding_roundtrips_with_old_json_defaults() {
        let old = serde_json::json!({
            "backend": "legacy",
            "observation_seq": 2
        });
        let parsed: ObservationBinding = serde_json::from_value(old).unwrap();
        assert_eq!(parsed.backend, "legacy");
        assert_eq!(parsed.display_scale, 1.0);
        assert!(!parsed.coordinate_space_known);
        let original = binding();
        let round = serde_json::to_value(&original).unwrap();
        let back: ObservationBinding = serde_json::from_value(round).unwrap();
        assert_eq!(back, original);
    }
}
