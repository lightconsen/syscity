//! Native X11 foundation: RandR geometry, EWMH window observation, process
//! generation and hit testing.
//!
//! The data model and coordinate rules are pure and tested on every host. The
//! wire implementation uses `x11rb` only under `cfg(target_os = "linux")`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use serde::{Deserialize, Serialize};

use crate::display::{DisplayGeometry, DisplayInfo};
use crate::platform_linux::preflight::LiveWindow;
use crate::platform_linux::x11_input::{CleanupReport, InputError, NativeInputBackend};
use crate::types::{HitTestResult, ObservationBinding, Occluder, Point, Rect};

/// X11 backend name recorded in observation bindings and diagnostics.
pub const BACKEND_X11_NATIVE: &str = "x11_native";
/// Legacy CLI fallback name.
pub const BACKEND_X11_LEGACY_CLI: &str = "x11_legacy_cli";

/// A RandR mode reported by the X server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RandRMode {
    pub id: u32,
    pub width: u16,
    pub height: u16,
    pub refresh_hz: Option<i32>,
}

/// A RandR CRTC (one scanning-out head).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RandRCrtc {
    pub id: u32,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub mode: u32,
    /// Clockwise rotation in degrees: 0, 90, 180 or 270.
    pub rotation_deg: u16,
    pub outputs: Vec<u32>,
}

/// A RandR output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RandROutput {
    pub id: u32,
    pub name: String,
    pub connected: bool,
    pub crtc: Option<u32>,
    pub primary: bool,
    pub make: Option<String>,
    pub model: Option<String>,
}

/// A point-in-time view of RandR outputs, CRTCs and modes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RandRSnapshot {
    pub outputs: Vec<RandROutput>,
    pub crtcs: Vec<RandRCrtc>,
    pub modes: Vec<RandRMode>,
    pub screen_width: u32,
    pub screen_height: u32,
}

impl RandRSnapshot {
    fn mode(&self, id: u32) -> Option<&RandRMode> {
        self.modes.iter().find(|m| m.id == id)
    }

    fn crtc(&self, id: u32) -> Option<&RandRCrtc> {
        self.crtcs.iter().find(|c| c.id == id)
    }

    /// Scale factor for the primary output (physical mode width / logical
    /// CRTC width), or 1.0 when it cannot be established.
    pub fn primary_scale(&self) -> f64 {
        let primary = self
            .outputs
            .iter()
            .find(|o| o.primary && o.connected)
            .or_else(|| self.outputs.iter().find(|o| o.connected));
        let Some(output) = primary else {
            return 1.0;
        };
        let Some(crtc) = output.crtc.and_then(|id| self.crtc(id)) else {
            return 1.0;
        };
        scale_for(crtc, self.mode(crtc.mode))
    }

    /// The logical geometry, primary-relative.
    pub fn geometry(&self) -> DisplayGeometry {
        geometry_from_randr(self)
    }
}

fn scale_for(crtc: &RandRCrtc, mode: Option<&RandRMode>) -> f64 {
    let Some(mode) = mode else {
        return 1.0;
    };
    if crtc.width == 0 || crtc.height == 0 {
        return 1.0;
    }
    let physical_width = if crtc.rotation_deg == 90 || crtc.rotation_deg == 270 {
        mode.height as f64
    } else {
        mode.width as f64
    };
    let scale = physical_width / crtc.width as f64;
    if (scale - 1.0).abs() < 0.01 || scale <= 0.0 {
        1.0
    } else {
        scale
    }
}

/// Convert a RandR snapshot to logical display geometry relative to the
/// primary output.
///
/// The primary display is placed at (0, 0). Monitors left of or above the
/// primary keep **negative** coordinates rather than being clamped to the
/// origin: the screenshot pixel→screen mapping uses the union origin, so
/// clamping would move every click on the left monitor by the primary's width.
/// If no primary output is known the first connected output anchors the space.
pub fn geometry_from_randr(snapshot: &RandRSnapshot) -> DisplayGeometry {
    let primary_id = snapshot
        .outputs
        .iter()
        .find(|o| o.primary && o.connected)
        .map(|o| o.id);
    let mut resolved: Vec<(bool, u32, i32, i32, DisplayInfo)> = Vec::new();
    let mut primary_origin: Option<(i32, i32)> = None;

    // Primary first so its raw CRTC position anchors the origin. When no
    // output is flagged primary, the first connected output anchors.
    let mut ordered: Vec<&RandROutput> = snapshot.outputs.iter().collect();
    ordered.sort_by_key(|o| {
        let is_primary = primary_id.map(|p| p == o.id).unwrap_or(false);
        (!is_primary, o.id)
    });

    let mut anchor_raw: Option<(i32, i32)> = None;
    for output in &ordered {
        if !output.connected {
            continue;
        }
        let Some(crtc_id) = output.crtc else {
            continue;
        };
        let Some(crtc) = snapshot.crtc(crtc_id) else {
            continue;
        };
        if crtc.width == 0 || crtc.height == 0 {
            continue;
        }
        let is_primary = primary_id.map(|p| p == output.id).unwrap_or(false);
        if anchor_raw.is_none() {
            anchor_raw = Some((crtc.x, crtc.y));
            primary_origin = anchor_raw;
        }
        let (origin_x, origin_y) = anchor_raw.unwrap_or((0, 0));
        let mut info =
            DisplayInfo::new(crtc.x - origin_x, crtc.y - origin_y, crtc.width, crtc.height)
                .named(output.name.clone());
        if is_primary
            || (primary_id.is_none() && primary_origin == anchor_raw && resolved.is_empty())
        {
            info.primary = true;
        }
        resolved.push((info.primary, output.id, crtc.x, crtc.y, info));
    }

    // If the primary output had no CRTC but another did, promote the output
    // that anchored the space (the first in output-id order after sorting
    // primary first) to primary so DisplayGeometry::primary() is meaningful.
    if !resolved.iter().any(|(p, _, _, _, _)| *p) {
        if let Some(first) = resolved.first_mut() {
            first.0 = true;
            first.4.primary = true;
        }
    }

    resolved.sort_by_key(|(is_primary, id, _, _, _)| (!*is_primary, *id));
    DisplayGeometry::new(resolved.into_iter().map(|(_, _, _, _, d)| d).collect())
}

/// Build an [`ObservationBinding`] for the primary display and optional raw
/// snapshot.
pub fn display_binding_fields(
    snapshot: &RandRSnapshot,
) -> (Option<String>, Option<Rect>, f64, bool) {
    let geometry = snapshot.geometry();
    let primary = geometry.primary();
    let union = geometry.union();
    match primary {
        Some(info) => (
            Some(format!("x11:screen:{}", info.name.as_deref().unwrap_or("primary"))),
            union,
            snapshot.primary_scale(),
            union.is_some(),
        ),
        None => (None, None, 1.0, false),
    }
}

/// Parsed process identity from `/proc/<pid>/stat`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessIdentity {
    pub pid: i32,
    /// Start time in clock ticks since boot; changes when a PID is reused.
    pub generation: u64,
}

/// Parse `/proc/<pid>/stat`.
///
/// `comm` is enclosed in parentheses and may itself contain spaces or `)`, so
/// the split is anchored on the *last* `)` before splitting the remaining
/// whitespace-separated fields rather than naive whitespace splitting.
pub fn parse_proc_stat(pid: i32, stat: &str) -> Option<ProcessIdentity> {
    let rparen = stat.rfind(')')?;
    let rest = stat.get(rparen + 1..)?;
    let fields: Vec<&str> = rest.split_whitespace().collect();
    // After comm, field 3 (state) is fields[0]; field 22 (starttime) is
    // fields[19].
    let starttime = fields.get(19)?.parse::<u64>().ok()?;
    Some(ProcessIdentity { pid, generation: starttime })
}

/// Read the process generation (starttime) for `pid` from `/proc`.
pub fn process_generation(pid: i32) -> Option<u64> {
    if pid <= 0 {
        return None;
    }
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    parse_proc_stat(pid, &stat).map(|p| p.generation)
}

/// Read the command/name of `pid` from `/proc/<pid>/comm`.
pub fn process_name(pid: i32) -> Option<String> {
    if pid <= 0 {
        return None;
    }
    let name = std::fs::read_to_string(format!("/proc/{pid}/comm")).ok()?;
    let trimmed = name.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Stable X11 window id string used in bindings/evidence.
pub fn window_id_string(window: u64) -> String {
    format!("x11:0x{window:x}")
}

/// Raw window plus its EWMH/ICCCM properties.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct X11Window {
    pub id: u64,
    pub title: Option<String>,
    pub class: Option<String>,
    pub pid: Option<i32>,
    pub process_generation: Option<u64>,
    pub bounds: Option<Rect>,
    pub mapped: bool,
    pub minimized: bool,
    pub override_redirect: bool,
    pub input_shaped: bool,
    pub window_type: Option<String>,
    pub wm_state: Vec<String>,
}

impl X11Window {
    pub fn id_string(&self) -> String {
        window_id_string(self.id)
    }

    pub fn app_name(&self) -> Option<String> {
        self.class
            .clone()
            .filter(|c| !c.is_empty())
            .or_else(|| self.title.clone())
            .or_else(|| self.pid.and_then(process_name))
    }

    pub fn to_live_window(&self, _active: bool) -> LiveWindow {
        LiveWindow {
            id: self.id_string(),
            title: self.title.clone(),
            role: self.window_type.clone().or_else(|| Some("window".into())),
            app_name: self.app_name(),
            app_pid: self.pid,
            process_generation: self.process_generation,
            bounds: self.bounds,
            mapped: self.mapped,
            minimized: self.minimized,
            override_redirect: self.override_redirect,
            input_shaped: self.input_shaped,
        }
    }
}

/// A desktop observation assembled from X11 window properties and RandR.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DesktopObservation {
    pub backend: String,
    pub session_generation: u64,
    pub display_id: Option<String>,
    pub display_bounds: Option<Rect>,
    pub display_scale: f64,
    pub coordinate_space_known: bool,
    /// Bottom-to-top stacking order (`_NET_CLIENT_LIST_STACKING`).
    pub windows: Vec<LiveWindow>,
    pub windows_complete: bool,
    pub active_window: Option<String>,
    pub focus_window: Option<String>,
    pub active_app: Option<String>,
    pub active_pid: Option<i32>,
    pub process_generation: Option<u64>,
    pub error: Option<String>,
}

impl DesktopObservation {
    pub fn unavailable(reason: impl Into<String>) -> Self {
        Self {
            backend: "unavailable".to_string(),
            session_generation: 0,
            display_id: None,
            display_bounds: None,
            display_scale: 1.0,
            coordinate_space_known: false,
            windows: Vec::new(),
            windows_complete: false,
            active_window: None,
            focus_window: None,
            active_app: None,
            active_pid: None,
            process_generation: None,
            error: Some(reason.into()),
        }
    }

    fn bound_window(&self) -> Option<&LiveWindow> {
        self.active_window
            .as_deref()
            .and_then(|id| self.windows.iter().find(|w| w.id == id))
            .or_else(|| {
                self.focus_window
                    .as_deref()
                    .and_then(|id| self.windows.iter().find(|w| w.id == id))
            })
            .or_else(|| self.windows.iter().rev().find(|w| w.mapped))
    }

    /// Record this observation as a binding.
    pub fn binding(&self, snapshot_id: Option<u64>) -> ObservationBinding {
        let window = self.bound_window();
        let mut binding = ObservationBinding::new(self.backend.clone());
        binding.snapshot_id = snapshot_id;
        binding.session_generation = Some(self.session_generation);
        binding.display_id = self.display_id.clone();
        binding.display_bounds = self.display_bounds;
        binding.display_scale = self.display_scale;
        binding.coordinate_space_known = self.coordinate_space_known;
        binding.active_window = self.active_window.clone();
        binding.focus_window = self.focus_window.clone();
        if let Some(w) = window {
            binding.window_id = Some(w.id.clone());
            binding.app_pid = w.app_pid;
            binding.process_generation = w.process_generation;
            binding.app_name = w.app_name.clone();
            binding.window_bounds = w.bounds;
        }
        binding
    }

    /// Build preflight facts from this observation.
    pub fn facts(
        &self,
        binding: Option<ObservationBinding>,
        epoch: u64,
        provider_available: bool,
        provider_reason: Option<String>,
    ) -> crate::platform_linux::preflight::PreflightFacts {
        let mut facts = if provider_available {
            crate::platform_linux::preflight::PreflightFacts::new(
                binding.unwrap_or_else(|| self.binding(None)),
                self.windows.clone(),
            )
        } else {
            let mut f = crate::platform_linux::preflight::PreflightFacts::unavailable(
                provider_reason.unwrap_or_else(|| "native observation unavailable".to_string()),
            );
            f.current_binding = binding;
            f
        };
        facts.current_epoch = epoch;
        facts.windows_complete = self.windows_complete;
        facts
    }

    /// Topmost mapped window containing `point`, if any.
    pub fn window_at(&self, point: Point) -> Option<&LiveWindow> {
        self.windows.iter().rev().find(|w| {
            w.mapped && !w.minimized && w.bounds.is_some_and(|b| b.contains(point.x, point.y))
        })
    }

    pub fn hit_test(&self, point: Point, target: Option<&crate::ActionTarget>) -> HitTestResult {
        let top = match self.window_at(point) {
            Some(w) => w,
            None => {
                if self.windows_complete {
                    return HitTestResult::ReachesTarget;
                }
                return HitTestResult::Unknown;
            }
        };
        let target_window = target.and_then(|t| t.element.as_ref()).and_then(|element| {
            // An element's bounds are resolved relative to its window's
            // binding in the session; here the caller compares the element id
            // against the top window only when it is a window-like target.
            if is_window_role(&element.role) {
                element.label.as_deref()
            } else {
                None
            }
        });
        let matches = target
            .and_then(|t| t.app.as_deref())
            .zip(top.app_name.as_deref())
            .is_some_and(|(a, b)| a.eq_ignore_ascii_case(b))
            || target_window.is_some_and(|label| {
                top.title
                    .as_deref()
                    .is_some_and(|title| title.eq_ignore_ascii_case(label))
            })
            || target.is_none();
        if matches {
            HitTestResult::ReachesTarget
        } else {
            let mut occluder = Occluder::new(
                top.role.clone().unwrap_or_else(|| "window".to_string()),
                Some(
                    top.app_name
                        .clone()
                        .or_else(|| top.title.clone())
                        .unwrap_or_else(|| top.id.clone()),
                ),
            );
            if let Some(bounds) = top.bounds {
                occluder = occluder.with_bounds(bounds);
            }
            HitTestResult::InterceptedBy(occluder)
        }
    }
}

fn is_window_role(role: &str) -> bool {
    let r = role.to_ascii_lowercase();
    r.contains("window") || r.contains("frame") || r.contains("dialog")
}

/// Filter windows bottom→top to those currently in the client list and
/// attach active flag.
pub fn live_windows_from(windows: &[X11Window], active: Option<&str>) -> Vec<LiveWindow> {
    windows
        .iter()
        .map(|w| w.to_live_window(active == Some(w.id_string().as_str())))
        .collect()
}

/// Convert a primary-relative desktop point back to an X11 root coordinate.
///
/// XTest injects events in root coordinates. [`geometry_from_randr`] anchors
/// the primary output at (0, 0), so when the primary CRTC sits at another raw
/// origin (for example a monitor left of it) pointer and key events aimed at
/// a desktop point need the primary origin added back before dispatch.
/// Without a known primary CRTC the input point passes through unchanged.
pub fn raw_from_primary_relative(point: Point, snapshot: &RandRSnapshot) -> Point {
    let primary = snapshot
        .outputs
        .iter()
        .find(|o| o.primary && o.connected)
        .or_else(|| snapshot.outputs.iter().find(|o| o.connected));
    let origin = primary
        .and_then(|o| o.crtc)
        .and_then(|id| snapshot.crtc(id))
        .map(|c| (c.x, c.y));
    match origin {
        Some((x, y)) => Point::new(point.x.saturating_add(x), point.y.saturating_add(y)),
        None => point,
    }
}

/// Fixed RandR-shaped geometry for an Xvfb virtual display.
///
/// Xvfb can be started without a usable RandR output description; the size it
/// was started with is the desktop, at scale 1.0 and origin (0, 0). The output
/// name is the display value so bindings identify the virtual display.
pub fn fixed_display_snapshot(display: &str, width: u32, height: u32) -> RandRSnapshot {
    let mode_width = width.min(u16::MAX as u32) as u16;
    let mode_height = height.min(u16::MAX as u32) as u16;
    RandRSnapshot {
        outputs: vec![RandROutput {
            id: 1,
            name: display.to_string(),
            connected: true,
            crtc: Some(1),
            primary: true,
            make: Some("Xvfb".to_string()),
            model: None,
        }],
        crtcs: vec![RandRCrtc {
            id: 1,
            x: 0,
            y: 0,
            width,
            height,
            mode: 1,
            rotation_deg: 0,
            outputs: vec![1],
        }],
        modes: vec![RandRMode {
            id: 1,
            width: mode_width,
            height: mode_height,
            refresh_hz: None,
        }],
        screen_width: width,
        screen_height: height,
    }
}

/// Compute a primary-relative offset for a root coordinate.
pub fn primary_relative(point: Point, geometry: &DisplayGeometry) -> Point {
    match geometry.primary() {
        Some(p) => Point::new(point.x - p.x, point.y - p.y),
        None => point,
    }
}

/// Structured refusal codes for native EWMH window management.
pub const WINDOW_EWMH_UNAVAILABLE: &str = "ewmh_unavailable";
pub const WINDOW_ACTION_UNSUPPORTED: &str = "window_action_unsupported";
pub const WINDOW_MISSING: &str = "window_missing";
pub const WINDOW_AMBIGUOUS: &str = "window_ambiguous";
pub const WINDOW_NOT_MAPPED: &str = "window_not_mapped";
pub const WINDOW_UNMANAGED: &str = "window_unmanaged";
pub const INVALID_WINDOW_GEOMETRY: &str = "invalid_window_geometry";
pub const WINDOW_MANAGER_ERROR: &str = "window_manager_error";

/// Largest accepted window dimension / coordinate magnitude. Keeps a bad
/// model-supplied geometry from asking the X server for an absurd configure.
pub const MAX_WINDOW_DIMENSION: u32 = 16384;
pub const MAX_WINDOW_COORDINATE: i32 = 1_000_000;

/// A structured native window-management refusal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowActionError {
    pub code: String,
    pub reason: String,
    pub recovery: String,
}

impl WindowActionError {
    pub fn new(
        code: impl Into<String>,
        reason: impl Into<String>,
        recovery: impl Into<String>,
    ) -> Self {
        Self {
            code: code.into(),
            reason: reason.into(),
            recovery: recovery.into(),
        }
    }

    pub fn backend_unavailable(reason: impl Into<String>) -> Self {
        Self::new(
            crate::platform_linux::preflight::PROVIDER_UNAVAILABLE,
            reason,
            "start the X11 session with a working X server and retry after re-observing",
        )
    }

    pub fn ewmh_unavailable(reason: impl Into<String>) -> Self {
        Self::new(
            WINDOW_EWMH_UNAVAILABLE,
            reason,
            "run an EWMH-compliant window manager on this X11 display and retry after re-observing",
        )
    }

    pub fn unsupported(operation: &WindowOperation, reason: impl Into<String>) -> Self {
        Self::new(
            WINDOW_ACTION_UNSUPPORTED,
            format!("native EWMH {} is unavailable: {}", operation.action_name(), reason.into()),
            "start/use a window manager advertising the required EWMH atoms and retry",
        )
    }

    pub fn missing(query: &str) -> Self {
        Self::new(
            WINDOW_MISSING,
            format!("no window in the EWMH client list matches {query:?}"),
            "list_windows to find the current window id/name, re-observe, and retry",
        )
    }

    pub fn ambiguous(query: &str, count: usize) -> Self {
        Self::new(
            WINDOW_AMBIGUOUS,
            format!(
                "{count} windows in the EWMH client list match {query:?}; refusing to guess which one to mutate"
            ),
            "use a window_id (or a more specific title) so the mutation names one window",
        )
    }

    pub fn not_mapped(query: &str) -> Self {
        Self::new(
            WINDOW_NOT_MAPPED,
            format!("window {query:?} is not mapped (or is minimized); refusing to mutate it"),
            "activate the window first, re-observe, and retry",
        )
    }

    pub fn unmanaged(query: &str) -> Self {
        Self::new(
            WINDOW_UNMANAGED,
            format!("window {query:?} is override-redirect and not managed by the window manager"),
            "choose an EWMH-managed top-level window instead",
        )
    }

    pub fn invalid_geometry(reason: impl Into<String>) -> Self {
        Self::new(
            INVALID_WINDOW_GEOMETRY,
            reason,
            "supply a positive width/height within 1..=16384 and coordinates within ±1000000",
        )
    }

    pub fn manager_error(reason: impl Into<String>) -> Self {
        Self::new(
            WINDOW_MANAGER_ERROR,
            reason,
            "inspect the X11 diagnostics and re-observe before retrying",
        )
    }
}

/// A native window-management operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WindowOperation {
    Activate,
    Close,
    Minimize,
    Maximize,
    Move { x: i32, y: i32 },
    Resize { width: u32, height: u32 },
}

impl WindowOperation {
    pub fn action_name(self) -> &'static str {
        match self {
            WindowOperation::Activate => "activate_window",
            WindowOperation::Close => "close_window",
            WindowOperation::Minimize => "minimize_window",
            WindowOperation::Maximize => "maximize_window",
            WindowOperation::Move { .. } => "move_window",
            WindowOperation::Resize { .. } => "resize_window",
        }
    }

    /// Whether this operation may map a minimized/unmapped window first.
    pub fn maps_window(self) -> bool {
        matches!(self, WindowOperation::Activate)
    }

    /// Validate caller geometry before assigning a capability or touching X11.
    pub fn validate(self) -> Result<(), WindowActionError> {
        match self {
            WindowOperation::Resize { width, height } => {
                if width == 0
                    || height == 0
                    || width > MAX_WINDOW_DIMENSION
                    || height > MAX_WINDOW_DIMENSION
                {
                    return Err(WindowActionError::invalid_geometry(format!(
                        "resize width={width} height={height} is outside 1..={MAX_WINDOW_DIMENSION}"
                    )));
                }
            }
            WindowOperation::Move { x, y }
                if x.abs() > MAX_WINDOW_COORDINATE || y.abs() > MAX_WINDOW_COORDINATE =>
            {
                return Err(WindowActionError::invalid_geometry(format!(
                    "move target ({x}, {y}) is outside ±{MAX_WINDOW_COORDINATE}"
                )));
            }
            _ => {}
        }
        Ok(())
    }
}

/// Portable subset of EWMH atoms used to build client messages and decide
/// capability availability without an X connection (so it is unit-testable on
/// every host).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct WindowAtomSet {
    pub net_active_window: u32,
    pub net_close_window: u32,
    pub net_wm_state: u32,
    pub net_wm_state_maximized_vert: u32,
    pub net_wm_state_maximized_horz: u32,
    pub wm_change_state: u32,
    pub net_moveresize_window: u32,
}

/// Client messages planned for the four message-based EWMH operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EwmhClientMessage {
    Activate,
    Close,
    Minimize,
    Maximize,
}

impl EwmhClientMessage {
    pub fn atom_name(self) -> &'static str {
        match self {
            EwmhClientMessage::Activate => "_NET_ACTIVE_WINDOW",
            EwmhClientMessage::Close => "_NET_CLOSE_WINDOW",
            EwmhClientMessage::Minimize => "WM_CHANGE_STATE",
            EwmhClientMessage::Maximize => "_NET_WM_STATE",
        }
    }

    pub fn atom(self, atoms: &WindowAtomSet) -> u32 {
        match self {
            EwmhClientMessage::Activate => atoms.net_active_window,
            EwmhClientMessage::Close => atoms.net_close_window,
            EwmhClientMessage::Minimize => atoms.wm_change_state,
            EwmhClientMessage::Maximize => atoms.net_wm_state,
        }
    }

    /// EWMH 1.5 data.l[0..5] for the client message.
    pub fn data(self, atoms: &WindowAtomSet) -> [u32; 5] {
        match self {
            // Source indication 2 = direct user action / pager-like tool.
            EwmhClientMessage::Activate => [2, 0, 0, 0, 0],
            // Timestamp 0 (none) and source indication 2.
            EwmhClientMessage::Close => [0, 2, 0, 0, 0],
            // ICCCM WM_CHANGE_STATE with IconicState (3).
            EwmhClientMessage::Minimize => [3, 0, 0, 0, 0],
            // Add (1), maximize vertical + horizontal, source 2. Add rather
            // than toggle so a retry cannot undo a maximize that succeeded
            // before an ambiguous failure.
            EwmhClientMessage::Maximize => [
                1,
                atoms.net_wm_state_maximized_vert,
                atoms.net_wm_state_maximized_horz,
                2,
                0,
            ],
        }
    }
}

impl WindowOperation {
    /// The client message a message-based operation sends, if any.
    pub fn client_message(self) -> Option<EwmhClientMessage> {
        match self {
            WindowOperation::Activate => Some(EwmhClientMessage::Activate),
            WindowOperation::Close => Some(EwmhClientMessage::Close),
            WindowOperation::Minimize => Some(EwmhClientMessage::Minimize),
            WindowOperation::Maximize => Some(EwmhClientMessage::Maximize),
            WindowOperation::Move { .. } | WindowOperation::Resize { .. } => None,
        }
    }
}

/// Map a desktop window-mutation action to its query and EWMH operation.
pub fn window_mutation_from_action(
    action: &crate::DesktopAction,
) -> Option<(&str, WindowOperation)> {
    match action {
        crate::DesktopAction::ActivateWindow { title_pattern } => {
            Some((title_pattern.as_str(), WindowOperation::Activate))
        }
        crate::DesktopAction::CloseWindow { title_pattern } => {
            Some((title_pattern.as_str(), WindowOperation::Close))
        }
        crate::DesktopAction::MoveWindow { title_pattern, x, y } => {
            Some((title_pattern.as_str(), WindowOperation::Move { x: *x, y: *y }))
        }
        crate::DesktopAction::ResizeWindow { title_pattern, width, height } => Some((
            title_pattern.as_str(),
            WindowOperation::Resize { width: *width, height: *height },
        )),
        crate::DesktopAction::MinimizeWindow { title_pattern } => {
            Some((title_pattern.as_str(), WindowOperation::Minimize))
        }
        crate::DesktopAction::MaximizeWindow { title_pattern } => {
            Some((title_pattern.as_str(), WindowOperation::Maximize))
        }
        _ => None,
    }
}

/// Native EWMH capability report used both in diagnostics/refusals and by the
/// tool/adapter to fail closed when a manager lacks a required atom.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct WindowManagementCapabilities {
    pub ewmh: bool,
    pub list_windows: bool,
    pub get_window_geometry: bool,
    pub activate: bool,
    pub close: bool,
    pub minimize: bool,
    pub maximize: bool,
    pub move_window: bool,
    pub resize: bool,
    pub reason: Option<String>,
}

impl WindowManagementCapabilities {
    pub fn supports(&self, operation: WindowOperation) -> bool {
        match operation {
            WindowOperation::Activate => self.activate,
            WindowOperation::Close => self.close,
            WindowOperation::Minimize => self.minimize,
            WindowOperation::Maximize => self.maximize,
            WindowOperation::Move { .. } => self.move_window,
            WindowOperation::Resize { .. } => self.resize,
        }
    }

    pub fn refusal_reason(&self, operation: WindowOperation) -> String {
        if !self.ewmh {
            return self
                .reason
                .clone()
                .unwrap_or_else(|| "EWMH window manager is not present".to_string());
        }
        self.reason.clone().unwrap_or_else(|| {
            format!(
                "the window manager's _NET_SUPPORTED does not advertise {}",
                operation.action_name()
            )
        })
    }
}

/// Result of a native EWMH window mutation, carrying the pre-mutation window
/// facts and the capabilities that admitted it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowActionReport {
    pub operation: String,
    pub window_id: String,
    pub window: LiveWindow,
    pub mapped_before: bool,
    pub minimized_before: bool,
    pub capabilities: WindowManagementCapabilities,
}

/// Derive window-management capabilities from EWMH validity and the root
/// `_NET_SUPPORTED` atom list.
pub fn window_management_capabilities(
    ewmh: bool,
    supported: &[u32],
    atoms: &WindowAtomSet,
) -> WindowManagementCapabilities {
    if !ewmh {
        return WindowManagementCapabilities {
            reason: Some("EWMH window manager is not present or failed its check window".into()),
            ..Default::default()
        };
    }
    if supported.is_empty() {
        return WindowManagementCapabilities {
            ewmh: true,
            reason: Some("EWMH _NET_SUPPORTED is absent or empty".into()),
            ..Default::default()
        };
    }
    let has = |atom: u32| supported.contains(&atom);
    WindowManagementCapabilities {
        ewmh: true,
        list_windows: true,
        get_window_geometry: true,
        activate: has(atoms.net_active_window),
        close: has(atoms.net_close_window),
        minimize: has(atoms.net_wm_state),
        maximize: has(atoms.net_wm_state)
            && has(atoms.net_wm_state_maximized_vert)
            && has(atoms.net_wm_state_maximized_horz),
        move_window: true,
        resize: true,
        reason: None,
    }
}

/// Parse an X11 window id from `x11:0x...`, `0x...` or decimal.
pub fn parse_window_id(value: &str) -> Option<u64> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    let body = trimmed.strip_prefix("x11:").unwrap_or(trimmed);
    if let Some(hex) = body.strip_prefix("0x").or_else(|| body.strip_prefix("0X")) {
        if hex.is_empty() || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        u64::from_str_radix(hex, 16).ok()
    } else if body.chars().all(|c| c.is_ascii_digit()) {
        body.parse::<u64>().ok()
    } else {
        None
    }
}

fn live_window_id_matches(id: &str, query: &str) -> bool {
    match (parse_window_id(id), parse_window_id(query)) {
        (Some(a), Some(b)) => a == b,
        _ => id.eq_ignore_ascii_case(query.trim()),
    }
}

/// Resolve one observed window by id or case-insensitive title/app substring.
///
/// Mutations pass `allow_ambiguous_first = false`: two matching windows is a
/// structured refusal rather than an arbitrary choice. Read-only geometry may
/// keep the legacy first-match behavior.
pub fn resolve_window<'a>(
    windows: &'a [LiveWindow],
    query: &str,
    id_only: bool,
    allow_ambiguous_first: bool,
) -> Result<&'a LiveWindow, WindowActionError> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Err(WindowActionError::missing(query));
    }
    if id_only {
        return windows
            .iter()
            .find(|w| live_window_id_matches(&w.id, trimmed))
            .ok_or_else(|| WindowActionError::missing(query));
    }
    if let Some(window) = windows
        .iter()
        .find(|w| live_window_id_matches(&w.id, trimmed))
    {
        return Ok(window);
    }
    let needle = trimmed.to_ascii_lowercase();
    let exact: Vec<&LiveWindow> = windows
        .iter()
        .filter(|w| {
            w.title
                .as_deref()
                .is_some_and(|t| t.trim().eq_ignore_ascii_case(trimmed))
                || w.app_name
                    .as_deref()
                    .is_some_and(|a| a.trim().eq_ignore_ascii_case(trimmed))
        })
        .collect();
    let candidates = if !exact.is_empty() {
        exact
    } else {
        windows
            .iter()
            .filter(|w| {
                w.title
                    .as_deref()
                    .is_some_and(|t| t.to_ascii_lowercase().contains(&needle))
                    || w.app_name
                        .as_deref()
                        .is_some_and(|a| a.to_ascii_lowercase().contains(&needle))
            })
            .collect()
    };
    match candidates.len() {
        0 => Err(WindowActionError::missing(query)),
        1 => Ok(candidates[0]),
        _ if allow_ambiguous_first => Ok(candidates[0]),
        n => Err(WindowActionError::ambiguous(query, n)),
    }
}

/// Geometry fields to send in ConfigureWindow for move/resize.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct WindowGeometryChange {
    pub x: Option<i32>,
    pub y: Option<i32>,
    pub width: Option<u32>,
    pub height: Option<u32>,
}

/// Validate and convert a move/resize operation into ConfigureWindow values.
pub fn window_geometry_change(
    operation: WindowOperation,
) -> Result<Option<WindowGeometryChange>, WindowActionError> {
    operation.validate()?;
    Ok(match operation {
        WindowOperation::Move { x, y } => Some(WindowGeometryChange {
            x: Some(x),
            y: Some(y),
            ..Default::default()
        }),
        WindowOperation::Resize { width, height } => Some(WindowGeometryChange {
            width: Some(width),
            height: Some(height),
            ..Default::default()
        }),
        _ => None,
    })
}

// ── Real X11 backend ─────────────────────────────────────────────────────────

#[cfg(target_os = "linux")]
mod real {
    use super::*;
    use x11rb::connection::Connection;
    use x11rb::protocol::randr::ConnectionExt as _;
    use x11rb::protocol::xfixes::ConnectionExt as _;
    use x11rb::protocol::xproto::{
        Atom, AtomEnum, ClientMessageEvent, ConfigureWindowAux, ConnectionExt as _, EventMask,
        MapState,
    };
    use x11rb::protocol::xtest::ConnectionExt as _;
    use x11rb::rust_connection::RustConnection;

    /// Cached interned atoms used by the EWMH reader.
    pub(crate) struct Atoms {
        pub net_supporting_wm_check: Atom,
        pub net_supported: Atom,
        pub net_close_window: Atom,
        pub net_wm_state_maximized_vert: Atom,
        pub net_wm_state_maximized_horz: Atom,
        pub wm_change_state: Atom,
        pub net_moveresize_window: Atom,
        pub net_client_list_stacking: Atom,
        pub net_active_window: Atom,
        pub net_wm_name: Atom,
        pub net_wm_pid: Atom,
        pub net_wm_state: Atom,
        pub net_wm_state_hidden: Atom,
        pub net_wm_state_modal: Atom,
        pub net_wm_window_type: Atom,
        pub net_wm_window_type_dialog: Atom,
        pub net_wm_window_type_utility: Atom,
        pub net_wm_window_type_dock: Atom,
        pub net_wm_window_type_normal: Atom,
        pub net_frame_extents: Atom,
        pub utf8_string: Atom,
        pub wm_class: Atom,
    }

    impl Atoms {
        fn intern(conn: &RustConnection, name: &str) -> Result<Atom, String> {
            conn.intern_atom(false, name.as_bytes())
                .map_err(|e| e.to_string())?
                .reply()
                .map(|r| r.atom)
                .map_err(|e| e.to_string())
        }

        pub fn new(conn: &RustConnection, _root: u32) -> Result<Self, String> {
            Ok(Self {
                net_supporting_wm_check: Self::intern(conn, "_NET_SUPPORTING_WM_CHECK")?,
                net_supported: Self::intern(conn, "_NET_SUPPORTED")?,
                net_close_window: Self::intern(conn, "_NET_CLOSE_WINDOW")?,
                net_wm_state_maximized_vert: Self::intern(conn, "_NET_WM_STATE_MAXIMIZED_VERT")?,
                net_wm_state_maximized_horz: Self::intern(conn, "_NET_WM_STATE_MAXIMIZED_HORZ")?,
                wm_change_state: Self::intern(conn, "WM_CHANGE_STATE")?,
                net_moveresize_window: Self::intern(conn, "_NET_MOVERESIZE_WINDOW")?,
                net_client_list_stacking: Self::intern(conn, "_NET_CLIENT_LIST_STACKING")?,
                net_active_window: Self::intern(conn, "_NET_ACTIVE_WINDOW")?,
                net_wm_name: Self::intern(conn, "_NET_WM_NAME")?,
                net_wm_pid: Self::intern(conn, "_NET_WM_PID")?,
                net_wm_state: Self::intern(conn, "_NET_WM_STATE")?,
                net_wm_state_hidden: Self::intern(conn, "_NET_WM_STATE_HIDDEN")?,
                net_wm_state_modal: Self::intern(conn, "_NET_WM_STATE_MODAL")?,
                net_wm_window_type: Self::intern(conn, "_NET_WM_WINDOW_TYPE")?,
                net_wm_window_type_dialog: Self::intern(conn, "_NET_WM_WINDOW_TYPE_DIALOG")?,
                net_wm_window_type_utility: Self::intern(conn, "_NET_WM_WINDOW_TYPE_UTILITY")?,
                net_wm_window_type_dock: Self::intern(conn, "_NET_WM_WINDOW_TYPE_DOCK")?,
                net_wm_window_type_normal: Self::intern(conn, "_NET_WM_WINDOW_TYPE_NORMAL")?,
                net_frame_extents: Self::intern(conn, "_NET_FRAME_EXTENTS")?,
                utf8_string: Self::intern(conn, "UTF8_STRING")?,
                wm_class: Self::intern(conn, "WM_CLASS")?,
            })
        }
    }

    pub(crate) struct X11State {
        pub conn: RustConnection,
        pub root: u32,
        pub screen_num: usize,
        pub root_depth: u8,
        pub atoms: Atoms,
        pub has_randr: bool,
        pub has_xfixes: bool,
        pub has_xtest: bool,
    }

    fn query_ext(conn: &RustConnection, name: &str) -> bool {
        conn.query_extension(name.as_bytes())
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .map(|reply| reply.present)
            .unwrap_or(false)
    }

    fn get_property(
        conn: &RustConnection,
        window: u32,
        property: Atom,
        type_: Atom,
    ) -> Result<Option<Vec<u8>>, String> {
        let reply = conn
            .get_property(false, window, property, type_, 0, 4096)
            .map_err(|e| e.to_string())?
            .reply()
            .map_err(|e| e.to_string())?;
        if reply.type_ == 0 || reply.value.is_empty() {
            Ok(None)
        } else {
            Ok(Some(reply.value))
        }
    }

    /// Like [`get_property`], but distinguishes an absent property (`None`)
    /// from a present zero-length list (`Some(empty)`). `_NET_CLIENT_LIST_STACKING`
    /// is legitimately empty on a desktop with no clients; that is complete
    /// observation, not a missing EWMH property.
    fn get_property_allow_empty(
        conn: &RustConnection,
        window: u32,
        property: Atom,
        type_: Atom,
    ) -> Result<Option<Vec<u8>>, String> {
        let reply = conn
            .get_property(false, window, property, type_, 0, 4096)
            .map_err(|e| e.to_string())?
            .reply()
            .map_err(|e| e.to_string())?;
        if reply.type_ == 0 {
            Ok(None)
        } else {
            Ok(Some(reply.value))
        }
    }

    fn atom_list(bytes: &[u8]) -> Vec<u32> {
        bytes
            .chunks_exact(4)
            .map(|c| u32::from_ne_bytes([c[0], c[1], c[2], c[3]]))
            .collect()
    }

    fn string_bytes(bytes: &[u8]) -> Option<String> {
        let s = String::from_utf8_lossy(bytes)
            .trim_end_matches('\0')
            .to_string();
        if s.is_empty() {
            None
        } else {
            Some(s)
        }
    }

    impl X11State {
        pub fn connect(display: Option<&str>) -> Result<Self, String> {
            let (conn, screen_num) =
                RustConnection::connect(display).map_err(|e| format!("X11 connect: {e}"))?;
            let screen = conn
                .setup()
                .roots
                .get(screen_num)
                .ok_or_else(|| "X11 setup reported no screen".to_string())?;
            let root = screen.root;
            let root_depth = screen.root_depth;
            let atoms = Atoms::new(&conn, root)?;
            let has_randr = query_ext(&conn, "RANDR");
            let has_xfixes = query_ext(&conn, "XFIXES");
            let has_xtest = query_ext(&conn, "XTEST");
            Ok(Self {
                conn,
                root,
                screen_num,
                root_depth,
                atoms,
                has_randr,
                has_xfixes,
                has_xtest,
            })
        }

        fn active_window(&self) -> Option<u64> {
            let bytes = get_property(
                &self.conn,
                self.root,
                self.atoms.net_active_window,
                AtomEnum::WINDOW.into(),
            )
            .ok()
            .flatten()?;
            atom_list(&bytes).first().map(|w| u64::from(*w))
        }

        fn focus_window(&self) -> Option<u64> {
            let focus = self.conn.get_input_focus().ok()?.reply().ok()?.focus;
            if focus == self.root || focus == x11rb::NONE {
                None
            } else {
                Some(u64::from(focus))
            }
        }

        pub(crate) fn has_ewmh(&self) -> bool {
            let Some(bytes) = get_property(
                &self.conn,
                self.root,
                self.atoms.net_supporting_wm_check,
                AtomEnum::WINDOW.into(),
            )
            .ok()
            .flatten() else {
                return false;
            };
            let Some(check) = atom_list(&bytes).first().copied() else {
                return false;
            };
            let Some(child_bytes) = get_property(
                &self.conn,
                check,
                self.atoms.net_supporting_wm_check,
                AtomEnum::WINDOW.into(),
            )
            .ok()
            .flatten() else {
                return false;
            };
            atom_list(&child_bytes).first().copied() == Some(check)
        }

        fn read_window(&self, id: u64) -> Option<X11Window> {
            let window = u32::try_from(id).ok()?;
            let attrs = self.conn.get_window_attributes(window).ok()?.reply().ok()?;
            let translated = self
                .conn
                .translate_coordinates(window, self.root, 0, 0)
                .ok()?
                .reply()
                .ok()?;
            let geometry = self.conn.get_geometry(window).ok()?.reply().ok()?;
            let map_state = attrs.map_state == MapState::VIEWABLE;
            let bounds = Some(Rect::new(
                translated.dst_x as i32,
                translated.dst_y as i32,
                geometry.width as u32,
                geometry.height as u32,
            ));

            let title =
                get_property(&self.conn, window, self.atoms.net_wm_name, self.atoms.utf8_string)
                    .ok()
                    .flatten()
                    .and_then(|b| string_bytes(&b))
                    .or_else(|| {
                        get_property(
                            &self.conn,
                            window,
                            AtomEnum::WM_NAME.into(),
                            AtomEnum::STRING.into(),
                        )
                        .ok()
                        .flatten()
                        .and_then(|b| string_bytes(&b))
                    });

            let class =
                get_property(&self.conn, window, self.atoms.wm_class, AtomEnum::STRING.into())
                    .ok()
                    .flatten()
                    .and_then(|bytes| {
                        let parts: Vec<String> = bytes
                            .split(|b| *b == 0)
                            .filter(|p| !p.is_empty())
                            .map(|p| String::from_utf8_lossy(p).to_string())
                            .collect();
                        parts.last().cloned()
                    });

            let pid =
                get_property(&self.conn, window, self.atoms.net_wm_pid, AtomEnum::CARDINAL.into())
                    .ok()
                    .flatten()
                    .and_then(|b| atom_list(&b).first().copied())
                    .and_then(|p| i32::try_from(p).ok());

            let wm_state_atoms =
                get_property(&self.conn, window, self.atoms.net_wm_state, AtomEnum::ATOM.into())
                    .ok()
                    .flatten()
                    .map(|b| atom_list(&b))
                    .unwrap_or_default();
            let minimized = wm_state_atoms.contains(&self.atoms.net_wm_state_hidden);
            let mut wm_state = Vec::new();
            if minimized {
                wm_state.push("hidden".to_string());
            }
            if wm_state_atoms.contains(&self.atoms.net_wm_state_modal) {
                wm_state.push("modal".to_string());
            }

            let type_atoms = get_property(
                &self.conn,
                window,
                self.atoms.net_wm_window_type,
                AtomEnum::ATOM.into(),
            )
            .ok()
            .flatten()
            .map(|b| atom_list(&b))
            .unwrap_or_default();
            let window_type = if type_atoms.contains(&self.atoms.net_wm_window_type_dialog) {
                Some("dialog".to_string())
            } else if type_atoms.contains(&self.atoms.net_wm_window_type_utility) {
                Some("utility".to_string())
            } else if type_atoms.contains(&self.atoms.net_wm_window_type_dock) {
                Some("dock".to_string())
            } else if type_atoms.contains(&self.atoms.net_wm_window_type_normal) {
                Some("normal".to_string())
            } else {
                None
            };

            // A window may publish a frame extents hint; the client geometry
            // is what coordinates inside the client refer to, so bounds stay
            // client-relative.
            let _ = self.atoms.net_frame_extents;

            Some(X11Window {
                id,
                title,
                class,
                pid,
                process_generation: pid.and_then(process_generation),
                bounds,
                mapped: map_state,
                minimized,
                override_redirect: attrs.override_redirect,
                input_shaped: true,
                window_type,
                wm_state,
            })
        }

        fn client_list_stacking(&self) -> Option<Vec<u64>> {
            if self.has_ewmh() {
                let bytes = get_property_allow_empty(
                    &self.conn,
                    self.root,
                    self.atoms.net_client_list_stacking,
                    AtomEnum::WINDOW.into(),
                )
                .ok()
                .flatten()?;
                return Some(atom_list(&bytes).into_iter().map(u64::from).collect());
            }
            let tree = self.conn.query_tree(self.root).ok()?.reply().ok()?;
            Some(tree.children.into_iter().map(u64::from).collect())
        }

        pub fn observe(&self) -> DesktopObservation {
            let stack_opt = self.client_list_stacking();
            // Complete means an EWMH client list was actually read. If the
            // property fetch failed, the fallback query-tree list is only a
            // heuristic and callers must not treat it as complete stacking.
            let complete = self.has_ewmh() && stack_opt.is_some();
            let stack = stack_opt.unwrap_or_default();
            let active_id = self.active_window();
            let focus_id = self.focus_window();
            let active_str = active_id.map(window_id_string);
            let focus_str = focus_id.map(window_id_string);

            let mut windows = Vec::new();
            for id in stack {
                if let Some(win) = self.read_window(id) {
                    windows.push(win);
                }
            }
            let live = live_windows_from(&windows, active_str.as_deref());
            let active = active_id
                .and_then(|id| windows.iter().find(|w| w.id == id))
                .or_else(|| focus_id.and_then(|id| windows.iter().find(|w| w.id == id)));

            let (display_id, display_bounds, display_scale, coordinate_known) = if self.has_randr {
                match self.randr_snapshot() {
                    Ok(snapshot) => display_binding_fields(&snapshot),
                    Err(_) => (None, None, 1.0, false),
                }
            } else {
                (None, None, 1.0, false)
            };

            DesktopObservation {
                backend: BACKEND_X11_NATIVE.to_string(),
                session_generation: 0,
                display_id,
                display_bounds,
                display_scale,
                coordinate_space_known: coordinate_known,
                windows: live,
                windows_complete: complete,
                active_window: active_str,
                focus_window: focus_str,
                active_app: active.and_then(|w| w.app_name()),
                active_pid: active.and_then(|w| w.pid),
                process_generation: active.and_then(|w| w.process_generation),
                error: None,
            }
        }

        pub fn randr_snapshot(&self) -> Result<RandRSnapshot, String> {
            if !self.has_randr {
                return Err("RANDR extension is not available".to_string());
            }
            let resources = self
                .conn
                .randr_get_screen_resources_current(self.root)
                .map_err(|e| e.to_string())?
                .reply()
                .map_err(|e| e.to_string())?;
            let primary = self
                .conn
                .randr_get_output_primary(self.root)
                .map_err(|e| e.to_string())?
                .reply()
                .map(|r| r.output)
                .unwrap_or(0);
            let modes: Vec<RandRMode> = resources
                .modes
                .iter()
                .map(|m| RandRMode {
                    id: m.id,
                    width: m.width,
                    height: m.height,
                    refresh_hz: if m.htotal > 0 && m.vtotal > 0 && m.dot_clock > 0 {
                        Some(
                            ((m.dot_clock as f64) / (m.htotal as f64 * m.vtotal as f64) * 1000.0)
                                as i32,
                        )
                    } else {
                        None
                    },
                })
                .collect();
            let mut crtcs = Vec::new();
            for crtc_id in &resources.crtcs {
                let Some(reply) = self
                    .conn
                    .randr_get_crtc_info(*crtc_id, resources.config_timestamp)
                    .ok()
                    .and_then(|c| c.reply().ok())
                else {
                    continue;
                };
                let raw: u16 = reply.rotation.into();
                let rotation_deg = if raw & 0x0002 != 0 {
                    90
                } else if raw & 0x0004 != 0 {
                    180
                } else if raw & 0x0008 != 0 {
                    270
                } else {
                    0
                };
                crtcs.push(RandRCrtc {
                    id: *crtc_id,
                    x: i32::from(reply.x),
                    y: i32::from(reply.y),
                    width: u32::from(reply.width),
                    height: u32::from(reply.height),
                    mode: reply.mode,
                    rotation_deg,
                    outputs: reply.outputs,
                });
            }
            let mut outputs = Vec::new();
            for output_id in &resources.outputs {
                let Some(reply) = self
                    .conn
                    .randr_get_output_info(*output_id, resources.config_timestamp)
                    .ok()
                    .and_then(|c| c.reply().ok())
                else {
                    continue;
                };
                let name = String::from_utf8_lossy(&reply.name).to_string();
                outputs.push(RandROutput {
                    id: *output_id,
                    name,
                    connected: reply.connection == x11rb::protocol::randr::Connection::CONNECTED,
                    crtc: if reply.crtc == 0 {
                        None
                    } else {
                        Some(reply.crtc)
                    },
                    primary: *output_id == primary,
                    make: None,
                    model: None,
                });
            }
            let screen = self
                .conn
                .setup()
                .roots
                .get(self.screen_num)
                .map(|s| (u32::from(s.width_in_pixels), u32::from(s.height_in_pixels)))
                .unwrap_or((0, 0));
            Ok(RandRSnapshot {
                outputs,
                crtcs,
                modes,
                screen_width: screen.0,
                screen_height: screen.1,
            })
        }

        pub fn capture_cursor(&self) -> Option<CursorImage> {
            if !self.has_xfixes {
                return None;
            }
            let reply = self.conn.xfixes_get_cursor_image().ok()?.reply().ok()?;
            Some(CursorImage {
                x: i32::from(reply.x),
                y: i32::from(reply.y),
                width: reply.width as u32,
                height: reply.height as u32,
                xhot: reply.xhot as u32,
                yhot: reply.yhot as u32,
                pixels_argb: reply.cursor_image,
            })
        }

        pub fn capture_raw(&self, region: Rect) -> Result<RawCapture, String> {
            let width = u16::try_from(region.width).map_err(|_| "capture width too large")?;
            let height = u16::try_from(region.height).map_err(|_| "capture height too large")?;
            let reply = self
                .conn
                .get_image(
                    x11rb::protocol::xproto::ImageFormat::Z_PIXMAP,
                    self.root,
                    region.x as i16,
                    region.y as i16,
                    width,
                    height,
                    u32::from(self.root_depth),
                )
                .map_err(|e| e.to_string())?
                .reply()
                .map_err(|e| e.to_string())?;
            Ok(RawCapture {
                x: region.x,
                y: region.y,
                width: region.width,
                height: region.height,
                depth: reply.depth,
                bytes: reply.data,
            })
        }

        pub fn pointer_position(&self) -> Result<Option<Point>, String> {
            let reply = self
                .conn
                .query_pointer(self.root)
                .map_err(|e| e.to_string())?
                .reply()
                .map_err(|e| e.to_string())?;
            Ok(Some(Point::new(i32::from(reply.root_x), i32::from(reply.root_y))))
        }

        fn window_atom_set(&self) -> WindowAtomSet {
            WindowAtomSet {
                net_active_window: self.atoms.net_active_window,
                net_close_window: self.atoms.net_close_window,
                net_wm_state: self.atoms.net_wm_state,
                net_wm_state_maximized_vert: self.atoms.net_wm_state_maximized_vert,
                net_wm_state_maximized_horz: self.atoms.net_wm_state_maximized_horz,
                wm_change_state: self.atoms.wm_change_state,
                net_moveresize_window: self.atoms.net_moveresize_window,
            }
        }

        fn supported_atoms(&self) -> Result<Option<Vec<u32>>, String> {
            get_property_allow_empty(
                &self.conn,
                self.root,
                self.atoms.net_supported,
                AtomEnum::ATOM.into(),
            )
            .map(|bytes| bytes.map(|b| atom_list(&b)))
        }

        pub fn window_capabilities(
            &self,
        ) -> Result<WindowManagementCapabilities, WindowActionError> {
            let ewmh = self.has_ewmh();
            if !ewmh {
                return Ok(window_management_capabilities(false, &[], &self.window_atom_set()));
            }
            let supported = self.supported_atoms().map_err(|e| {
                WindowActionError::ewmh_unavailable(format!("could not read _NET_SUPPORTED: {e}"))
            })?;
            Ok(window_management_capabilities(
                ewmh,
                &supported.unwrap_or_default(),
                &self.window_atom_set(),
            ))
        }

        fn send_root_client_message(
            &self,
            message: EwmhClientMessage,
            target: u32,
            atoms: &WindowAtomSet,
        ) -> Result<(), WindowActionError> {
            let event =
                ClientMessageEvent::new(32, target, message.atom(atoms), message.data(atoms));
            self.conn
                .send_event(
                    false,
                    self.root,
                    EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
                    event,
                )
                .map_err(|e| {
                    WindowActionError::manager_error(format!(
                        "could not queue {} client message: {e}",
                        message.atom_name()
                    ))
                })?
                .check()
                .map_err(|e| {
                    WindowActionError::manager_error(format!(
                        "{} client message failed: {e}",
                        message.atom_name()
                    ))
                })?;
            self.conn.flush().map_err(|e| {
                WindowActionError::manager_error(format!(
                    "could not flush {} client message: {e}",
                    message.atom_name()
                ))
            })
        }

        fn map_window_checked(&self, target: u32) -> Result<(), WindowActionError> {
            self.conn
                .map_window(target)
                .map_err(|e| {
                    WindowActionError::manager_error(format!("could not queue MapWindow: {e}"))
                })?
                .check()
                .map_err(|e| WindowActionError::manager_error(format!("MapWindow failed: {e}")))?;
            self.conn.flush().map_err(|e| {
                WindowActionError::manager_error(format!("MapWindow flush failed: {e}"))
            })
        }

        fn configure_window_checked(
            &self,
            target: u32,
            change: WindowGeometryChange,
        ) -> Result<(), WindowActionError> {
            let mut aux = ConfigureWindowAux::new();
            if let Some(x) = change.x {
                aux = aux.x(x);
            }
            if let Some(y) = change.y {
                aux = aux.y(y);
            }
            if let Some(width) = change.width {
                aux = aux.width(width);
            }
            if let Some(height) = change.height {
                aux = aux.height(height);
            }
            self.conn
                .configure_window(target, &aux)
                .map_err(|e| {
                    WindowActionError::manager_error(format!(
                        "could not queue ConfigureWindow: {e}"
                    ))
                })?
                .check()
                .map_err(|e| {
                    WindowActionError::manager_error(format!("ConfigureWindow failed: {e}"))
                })?;
            self.conn.flush().map_err(|e| {
                WindowActionError::manager_error(format!("ConfigureWindow flush failed: {e}"))
            })
        }

        pub fn perform_window_operation(
            &self,
            query: &str,
            operation: WindowOperation,
            id_only: bool,
            allow_ambiguous_first: bool,
        ) -> Result<WindowActionReport, WindowActionError> {
            operation.validate()?;
            let capabilities = self.window_capabilities()?;
            if !capabilities.supports(operation) {
                return Err(WindowActionError::unsupported(
                    &operation,
                    capabilities.refusal_reason(operation),
                ));
            }
            let observation = self.observe();
            if let Some(error) = observation.error {
                return Err(WindowActionError::manager_error(format!(
                    "desktop observation failed before {}: {error}",
                    operation.action_name()
                )));
            }
            if !observation.windows_complete {
                return Err(WindowActionError::ewmh_unavailable(
                    "_NET_CLIENT_LIST_STACKING could not be read; refusing to guess target windows",
                ));
            }
            let window =
                resolve_window(&observation.windows, query, id_only, allow_ambiguous_first)?;
            if window.override_redirect {
                return Err(WindowActionError::unmanaged(query));
            }
            let window_number = parse_window_id(&window.id)
                .and_then(|id| u32::try_from(id).ok())
                .ok_or_else(|| {
                    WindowActionError::manager_error(format!(
                        "observed window id {:?} is not a valid X11 window number",
                        window.id
                    ))
                })?;
            let mapped_before = window.mapped;
            let minimized_before = window.minimized;
            let needs_map = !mapped_before || minimized_before;
            if needs_map && !operation.maps_window() {
                return Err(WindowActionError::not_mapped(&window.id));
            }

            let atoms = self.window_atom_set();
            let mut map_then_activate = false;
            if needs_map {
                self.map_window_checked(window_number)?;
                if operation.maps_window() {
                    map_then_activate = true;
                }
            }
            if let Some(message) = operation.client_message() {
                self.send_root_client_message(message, window_number, &atoms)?;
                if map_then_activate {
                    // The map request and activation message are both queued
                    // on the same connection; one flush/check at the end keeps
                    // the ordering deterministic.
                    self.conn.flush().map_err(|e| {
                        WindowActionError::manager_error(format!(
                            "could not flush window activation: {e}"
                        ))
                    })?;
                }
            } else if let Some(change) = window_geometry_change(operation)? {
                self.configure_window_checked(window_number, change)?;
            }

            Ok(WindowActionReport {
                operation: operation.action_name().to_string(),
                window_id: window.id.clone(),
                window: window.clone(),
                mapped_before,
                minimized_before,
                capabilities,
            })
        }
    }

    /// Cursor bitmap returned by XFixes (`ARGB` pixels).
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct CursorImage {
        pub x: i32,
        pub y: i32,
        pub width: u32,
        pub height: u32,
        pub xhot: u32,
        pub yhot: u32,
        pub pixels_argb: Vec<u32>,
    }

    /// Raw ZPixmap bytes from `GetImage`.
    #[derive(Debug, Clone)]
    pub struct RawCapture {
        pub x: i32,
        pub y: i32,
        pub width: u32,
        pub height: u32,
        pub depth: u8,
        pub bytes: Vec<u8>,
    }

    /// Real XTest sink backed by its own X11 connection.
    pub struct X11TestSink {
        conn: RustConnection,
        root: u32,
        pointer: Option<Point>,
    }

    impl X11TestSink {
        pub fn connect(display: Option<&str>) -> Result<Self, String> {
            let (conn, screen_num) =
                RustConnection::connect(display).map_err(|e| format!("XTest connect: {e}"))?;
            if !query_ext(&conn, "XTEST") {
                return Err("XTEST extension is not available".to_string());
            }
            let root = conn
                .setup()
                .roots
                .get(screen_num)
                .map(|s| s.root)
                .ok_or_else(|| "XTest setup reported no screen".to_string())?;
            Ok(Self { conn, root, pointer: None })
        }
    }

    impl crate::platform_linux::x11_input::InputEventSink for X11TestSink {
        fn pointer_move(&mut self, x: i32, y: i32) -> Result<(), String> {
            self.conn
                .xtest_fake_input(6, 0, 0, self.root, x as i16, y as i16, 0)
                .map_err(|e| e.to_string())?;
            self.conn.flush().map_err(|e| e.to_string())?;
            self.pointer = Some(Point::new(x, y));
            Ok(())
        }

        fn button(&mut self, button: u8, press: bool) -> Result<(), String> {
            let event_type = if press { 4 } else { 5 };
            self.conn
                .xtest_fake_input(event_type, button, 0, self.root, 0, 0, 0)
                .map_err(|e| e.to_string())?;
            self.conn.flush().map_err(|e| e.to_string())?;
            Ok(())
        }

        fn key(&mut self, keycode: u8, press: bool) -> Result<(), String> {
            let event_type = if press { 2 } else { 3 };
            self.conn
                .xtest_fake_input(event_type, keycode, 0, self.root, 0, 0, 0)
                .map_err(|e| e.to_string())?;
            self.conn.flush().map_err(|e| e.to_string())?;
            Ok(())
        }

        fn sync(&mut self) -> Result<(), String> {
            // A round trip guarantees the server processed prior events; the
            // next call cannot overtake them.
            self.conn
                .get_input_focus()
                .map_err(|e| e.to_string())?
                .reply()
                .map_err(|e| e.to_string())?;
            Ok(())
        }

        fn pointer_position(&mut self) -> Result<Option<Point>, String> {
            let reply = self
                .conn
                .query_pointer(self.root)
                .map_err(|e| e.to_string())?
                .reply()
                .map_err(|e| e.to_string())?;
            let position = Point::new(i32::from(reply.root_x), i32::from(reply.root_y));
            self.pointer = Some(position);
            Ok(Some(position))
        }

        fn keyboard_mapping(&mut self) -> Result<crate::platform_linux::x11_input::Keymap, String> {
            let setup = self.conn.setup();
            let min = setup.min_keycode;
            let max = setup.max_keycode;
            let count = max.saturating_sub(min).saturating_add(1);
            let reply = self
                .conn
                .get_keyboard_mapping(min, count)
                .map_err(|e| e.to_string())?
                .reply()
                .map_err(|e| e.to_string())?;
            Ok(crate::platform_linux::x11_input::Keymap::new(
                min,
                max,
                reply.keysyms_per_keycode,
                reply.keysyms,
            ))
        }
    }
}

/// Native Linux desktop backend. On non-Linux hosts every operation reports
/// unavailable, so callers/tests can exercise the adapter without an X server.
pub struct LinuxNativeBackend {
    #[cfg(target_os = "linux")]
    state: Option<Mutex<real::X11State>>,
    #[cfg(not(target_os = "linux"))]
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    state: Option<()>,
    unavailable_reason: Option<String>,
    session_generation: u64,
    input: Option<Arc<NativeInputBackend>>,
    input_error: Option<String>,
    last_error: Mutex<Option<String>>,
    observation_count: AtomicU64,
    /// Fixed display geometry for a managed virtual display (Xvfb), overriding
    /// whatever RandR reports. `None` uses the live RandR snapshot.
    fixed_display: Option<RandRSnapshot>,
}

pub struct X11Diagnostics {
    pub backend: String,
    pub connected: bool,
    pub randr: bool,
    pub xfixes: bool,
    pub xtest: bool,
    pub ewmh: bool,
    pub input_ready: bool,
    pub session_generation: u64,
    pub error: Option<String>,
}

impl LinuxNativeBackend {
    /// Connect to the current `DISPLAY` using X11. Never panics.
    pub fn connect() -> Self {
        Self::connect_with_display(None)
    }

    /// Connect to a specific X11 `DISPLAY` string (for example `":99"`) rather
    /// than reading the process environment. Used by headless/Xvfb adapters
    /// sharing the native backend.
    pub fn connect_display(display: &str) -> Self {
        Self::connect_with_display(Some(display))
    }

    /// Connect to `display` and pin its desktop geometry to the fixed
    /// `width`×`height` at scale 1.0, as an Xvfb display starts with.
    pub fn connect_fixed_display(display: &str, width: u32, height: u32) -> Self {
        let mut backend = Self::connect_with_display(Some(display));
        backend.fixed_display = Some(fixed_display_snapshot(display, width, height));
        backend
    }

    /// Process-wide native backend for the `DISPLAY` named by the
    /// environment.
    ///
    /// The X11 adapter and the desktop-control tool both inject input into
    /// this display. Sharing one backend means they also share its X11
    /// connection and held-input ledger: a button left down by one is visible
    /// (and cleanable) from the other instead of each path holding a private
    /// ledger that says everything is released.
    ///
    /// Keyed by display and held weakly, so the connection closes once no
    /// caller references it and tests that point `DISPLAY` at different
    /// servers never inherit one another's state.
    pub fn shared() -> Arc<Self> {
        let display = std::env::var("DISPLAY").ok().filter(|d| !d.is_empty());
        Self::shared_for_display(display.as_deref())
    }

    /// Process-wide native backend for a specific display string.
    pub fn shared_for_display(display: Option<&str>) -> Arc<Self> {
        type Registry = Mutex<HashMap<Option<String>, Weak<LinuxNativeBackend>>>;
        static REGISTRY: OnceLock<Registry> = OnceLock::new();
        let registry = REGISTRY.get_or_init(|| Mutex::new(HashMap::new()));
        let key = display.map(str::to_string);
        let mut map = registry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(existing) = map.get(&key).and_then(Weak::upgrade) {
            if existing.is_available() {
                return existing;
            }
            // A cached backend whose connection is gone must not pin every
            // later caller to "unavailable"; drop it and reconnect.
            map.remove(&key);
        }
        let backend = Arc::new(Self::connect_with_display(display));
        map.insert(key, Arc::downgrade(&backend));
        backend
    }

    fn connect_with_display(display: Option<&str>) -> Self {
        #[cfg(target_os = "linux")]
        {
            let has_env_display = matches!(std::env::var("DISPLAY"), Ok(name) if !name.is_empty());
            if display.is_none() && !has_env_display {
                return Self::unavailable("DISPLAY is not set");
            }
            let display_name = display;
            match real::X11State::connect(display_name) {
                Ok(state) => {
                    let xtest = state.has_xtest;
                    let (input, input_error) = if xtest {
                        match real::X11TestSink::connect(display_name) {
                            Ok(sink) => (
                                Some(Arc::new(NativeInputBackend::new(
                                    Box::new(sink),
                                    "linux-x11",
                                ))),
                                None,
                            ),
                            Err(e) => (None, Some(e)),
                        }
                    } else {
                        (None, Some("XTEST extension is not available".to_string()))
                    };
                    Self {
                        state: Some(Mutex::new(state)),
                        unavailable_reason: None,
                        session_generation: 1,
                        input,
                        input_error,
                        last_error: Mutex::new(None),
                        observation_count: AtomicU64::new(0),
                        fixed_display: None,
                    }
                }
                Err(e) => {
                    let mut b = Self::unavailable(e);
                    b.input_error = Some("X11 connection unavailable".to_string());
                    b
                }
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = display;
            Self::unavailable("native X11 backend is only available on Linux")
        }
    }

    /// A backend that reports unavailable for every operation. Used in tests
    /// and on non-Linux hosts.
    pub fn unavailable(reason: impl Into<String>) -> Self {
        Self {
            state: None,
            unavailable_reason: Some(reason.into()),
            session_generation: 0,
            input: None,
            input_error: Some("native input unavailable".to_string()),
            last_error: Mutex::new(None),
            observation_count: AtomicU64::new(0),
            fixed_display: None,
        }
    }

    pub fn is_available(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            self.state.is_some()
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }

    pub fn unavailable_reason(&self) -> Option<String> {
        self.unavailable_reason
            .clone()
            .or_else(|| self.input_error.clone())
    }

    pub fn backend_name(&self) -> &'static str {
        if self.is_available() {
            BACKEND_X11_NATIVE
        } else {
            "unavailable"
        }
    }

    pub fn session_generation(&self) -> u64 {
        self.session_generation
    }

    /// Simulate a session reconnect (used by tests and when reconnecting);
    /// increments the generation so old looks/bindings are invalidated.
    pub fn bump_session_generation(&mut self) -> u64 {
        self.session_generation = self.session_generation.saturating_add(1);
        self.session_generation
    }

    #[cfg(target_os = "linux")]
    fn with_state<T>(
        &self,
        f: impl FnOnce(&real::X11State) -> Result<T, String>,
    ) -> Result<T, String> {
        let Some(state) = &self.state else {
            return Err(self
                .unavailable_reason
                .clone()
                .unwrap_or_else(|| "native X11 state unavailable".to_string()));
        };
        let state = state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let result = f(&state);
        if let Err(e) = &result {
            *self
                .last_error
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(e.clone());
        }
        result
    }

    #[cfg(not(target_os = "linux"))]
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    fn with_state<T>(&self, _f: impl FnOnce(&()) -> Result<T, String>) -> Result<T, String> {
        Err(self
            .unavailable_reason
            .clone()
            .unwrap_or_else(|| "native X11 backend unavailable".to_string()))
    }

    pub fn diagnostics(&self) -> X11Diagnostics {
        let error = self
            .last_error
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
            .or_else(|| self.unavailable_reason());
        #[cfg(target_os = "linux")]
        let (connected, randr, xfixes, xtest, ewmh) = match &self.state {
            Some(state) => {
                let state = state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                (true, state.has_randr, state.has_xfixes, state.has_xtest, state.has_ewmh())
            }
            None => (false, false, false, false, false),
        };
        #[cfg(not(target_os = "linux"))]
        let (connected, randr, xfixes, xtest, ewmh) = (false, false, false, false, false);
        X11Diagnostics {
            backend: self.backend_name().to_string(),
            connected,
            randr,
            xfixes,
            xtest,
            ewmh,
            input_ready: self.input_ready(),
            session_generation: self.session_generation,
            error,
        }
    }

    pub fn display_snapshot(&self) -> Result<RandRSnapshot, String> {
        if let Some(fixed) = &self.fixed_display {
            return Ok(fixed.clone());
        }
        #[cfg(target_os = "linux")]
        {
            self.with_state(|state| state.randr_snapshot())
        }
        #[cfg(not(target_os = "linux"))]
        {
            Err(self
                .unavailable_reason
                .clone()
                .unwrap_or_else(|| "native X11 backend unavailable".to_string()))
        }
    }

    /// Convert a primary-relative desktop point into the raw root coordinate
    /// XTest expects for this display.
    pub fn desktop_to_raw(&self, point: Point) -> Point {
        match self.display_snapshot() {
            Ok(snapshot) => raw_from_primary_relative(point, &snapshot),
            Err(_) => point,
        }
    }

    pub fn display_geometry(&self) -> Result<DisplayGeometry, String> {
        let snapshot = self.display_snapshot()?;
        let geometry = snapshot.geometry();
        if geometry.is_empty() {
            return Err("RandR reported no connected outputs".to_string());
        }
        Ok(geometry)
    }

    pub fn observe(&self) -> DesktopObservation {
        if !self.is_available() {
            return DesktopObservation::unavailable(
                self.unavailable_reason()
                    .unwrap_or_else(|| "native X11 backend unavailable".to_string()),
            );
        }
        self.observation_count.fetch_add(1, Ordering::SeqCst);
        #[cfg(target_os = "linux")]
        {
            match self.with_state(|state| Ok(state.observe())) {
                Ok(mut obs) => {
                    obs.session_generation = self.session_generation;
                    if let Some(fixed) = &self.fixed_display {
                        let (display_id, bounds, scale, known) = display_binding_fields(fixed);
                        obs.display_id = display_id;
                        obs.display_bounds = bounds;
                        obs.display_scale = scale;
                        obs.coordinate_space_known = known;
                    }
                    obs
                }
                Err(e) => DesktopObservation::unavailable(e),
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            DesktopObservation::unavailable("native X11 backend is only available on Linux")
        }
    }

    pub fn active_app(&self) -> Option<String> {
        self.observe().active_app
    }

    pub fn application_at(&self, point: Point) -> Option<String> {
        let observation = self.observe();
        observation
            .window_at(point)
            .and_then(|w| w.app_name.clone())
    }

    pub fn hit_test(&self, point: Point, target: Option<&crate::ActionTarget>) -> HitTestResult {
        let observation = self.observe();
        if observation.error.is_some() {
            return HitTestResult::Unknown;
        }
        observation.hit_test(point, target)
    }

    pub fn pointer_position(&self) -> Result<Option<Point>, String> {
        #[cfg(target_os = "linux")]
        {
            self.with_state(|state| state.pointer_position())
        }
        #[cfg(not(target_os = "linux"))]
        {
            Err("native X11 backend is only available on Linux".to_string())
        }
    }

    /// EWMH window-management capability report. Fails closed when the
    /// backend or EWMH is unavailable.
    pub fn window_capabilities(&self) -> Result<WindowManagementCapabilities, WindowActionError> {
        if !self.is_available() {
            return Err(WindowActionError::backend_unavailable(
                self.unavailable_reason()
                    .unwrap_or_else(|| "native X11 backend unavailable".to_string()),
            ));
        }
        #[cfg(target_os = "linux")]
        {
            let Some(state) = &self.state else {
                return Err(WindowActionError::backend_unavailable("native X11 state unavailable"));
            };
            let state = state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.window_capabilities()
        }
        #[cfg(not(target_os = "linux"))]
        {
            Err(WindowActionError::backend_unavailable(
                "native X11 window management is only available on Linux",
            ))
        }
    }

    /// Execute a native EWMH window mutation against one resolved window.
    ///
    /// Missing, ambiguous, unmanaged, unmapped (except activation, which maps
    /// first), or EWMH-unsupported targets come back as structured
    /// [`WindowActionError`] refusals and send no X request.
    pub fn mutate_window(
        &self,
        query: &str,
        operation: WindowOperation,
        id_only: bool,
    ) -> Result<WindowActionReport, WindowActionError> {
        if !self.is_available() {
            return Err(WindowActionError::backend_unavailable(
                self.unavailable_reason()
                    .unwrap_or_else(|| "native X11 backend unavailable".to_string()),
            ));
        }
        #[cfg(target_os = "linux")]
        {
            let Some(state) = &self.state else {
                return Err(WindowActionError::backend_unavailable("native X11 state unavailable"));
            };
            let state = state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let result = state.perform_window_operation(query, operation, id_only, false);
            if let Err(error) = &result {
                if error.code == WINDOW_MANAGER_ERROR {
                    *self
                        .last_error
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner()) =
                        Some(error.reason.clone());
                }
            }
            result
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (query, operation, id_only);
            Err(WindowActionError::backend_unavailable(
                "native X11 window management is only available on Linux",
            ))
        }
    }

    pub fn input(&self) -> Option<Arc<NativeInputBackend>> {
        self.input.clone()
    }

    pub fn input_error(&self) -> Option<String> {
        self.input_error.clone()
    }

    pub fn input_ready(&self) -> bool {
        match &self.input {
            Some(input) => input.input_ready(),
            None => false,
        }
    }

    pub fn cleanup_input(&self) -> Result<CleanupReport, InputError> {
        match &self.input {
            Some(input) => input.cleanup("linux-x11"),
            None => Err(InputError::Unavailable(
                self.input_error
                    .clone()
                    .unwrap_or_else(|| "native XTest input unavailable".to_string()),
            )),
        }
    }

    pub fn text_mappable(&self, text: &str) -> Result<bool, String> {
        let Some(input) = &self.input else {
            return Err(self
                .input_error
                .clone()
                .unwrap_or_else(|| "native XTest input unavailable".to_string()));
        };
        input.text_mappable(text).map_err(|e| e.to_string())
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn capture_screen(
        &self,
        region: Option<Rect>,
        include_cursor: bool,
    ) -> Result<crate::types::Screenshot, String> {
        use crate::platform_linux::x11_capture::{
            compose_capture, encode_png, CaptureRequest, RawImage,
        };
        let fixed = self.fixed_display.clone();
        let (geometry, raw, cursor) = self.with_state(|state| {
            let snapshot = match &fixed {
                Some(snapshot) => snapshot.clone(),
                None => state.randr_snapshot()?,
            };
            let geometry = snapshot.geometry();
            let union = geometry
                .union()
                .ok_or_else(|| "RandR reported no capture area".to_string())?;
            let requested = region.unwrap_or(union);
            let raw = state.capture_raw(requested)?;
            let cursor = if include_cursor {
                state.capture_cursor()
            } else {
                None
            };
            Ok((geometry, raw, cursor))
        })?;
        let raw_image = RawImage {
            x: raw.x,
            y: raw.y,
            width: raw.width,
            height: raw.height,
            depth: raw.depth,
            bytes: raw.bytes,
        };
        let cursor = cursor.map(|c| crate::platform_linux::x11_capture::CursorBitmap {
            x: c.x,
            y: c.y,
            width: c.width,
            height: c.height,
            xhot: c.xhot,
            yhot: c.yhot,
            pixels_argb: c.pixels_argb,
        });
        let request = CaptureRequest {
            region: region.unwrap_or_else(|| geometry.union().unwrap_or(Rect::new(0, 0, 0, 0))),
            include_cursor,
            backend: BACKEND_X11_NATIVE.to_string(),
        };
        let composed = compose_capture(&raw_image, cursor.as_ref(), &request)?;
        let png = encode_png(&composed)?;
        Ok(crate::types::Screenshot::new(png, composed.width, composed.height))
    }

    #[cfg(not(target_os = "linux"))]
    pub(crate) fn capture_screen(
        &self,
        _region: Option<Rect>,
        _include_cursor: bool,
    ) -> Result<crate::types::Screenshot, String> {
        Err("native X11 capture is only available on Linux".to_string())
    }

    /// Record a fresh observation binding.
    pub fn binding(
        &self,
        snapshot_id: Option<u64>,
        tracker: &crate::platform_linux::preflight::ObservationTracker,
    ) -> ObservationBinding {
        let observation = self.observe();
        let binding = observation.binding(snapshot_id);
        tracker.record_observation(binding)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn out(id: u32, name: &str, connected: bool, crtc: Option<u32>, primary: bool) -> RandROutput {
        RandROutput {
            id,
            name: name.into(),
            connected,
            crtc,
            primary,
            make: None,
            model: None,
        }
    }

    fn crtc(id: u32, x: i32, y: i32, w: u32, h: u32, mode: u32) -> RandRCrtc {
        RandRCrtc {
            id,
            x,
            y,
            width: w,
            height: h,
            mode,
            rotation_deg: 0,
            outputs: Vec::new(),
        }
    }

    #[test]
    fn primary_relative_geometry_keeps_negative_origins() {
        let snapshot = RandRSnapshot {
            outputs: vec![
                out(2, "HDMI-1", true, Some(22), false),
                out(1, "eDP-1", true, Some(11), true),
            ],
            crtcs: vec![
                crtc(11, 1920, 0, 1920, 1080, 1),
                crtc(22, 0, 180, 2560, 1440, 2),
            ],
            modes: vec![
                RandRMode {
                    id: 1,
                    width: 1920,
                    height: 1080,
                    refresh_hz: Some(60),
                },
                RandRMode {
                    id: 2,
                    width: 2560,
                    height: 1440,
                    refresh_hz: Some(60),
                },
            ],
            screen_width: 4480,
            screen_height: 1620,
        };
        let geometry = geometry_from_randr(&snapshot);
        let primary = geometry.primary().unwrap();
        assert!(primary.primary);
        assert_eq!((primary.x, primary.y, primary.width, primary.height), (0, 0, 1920, 1080));
        let left = geometry
            .displays
            .iter()
            .find(|d| d.name.as_deref() == Some("HDMI-1"))
            .unwrap();
        // Left of the primary keeps a negative x; above keeps negative y.
        assert_eq!((left.x, left.y, left.width, left.height), (-1920, 180, 2560, 1440));
        let union = geometry.union().unwrap();
        assert_eq!((union.x, union.y, union.width, union.height), (-1920, 0, 3840, 1620));
    }

    #[test]
    fn raw_from_primary_relative_adds_primary_origin() {
        let snapshot = RandRSnapshot {
            outputs: vec![
                out(2, "HDMI-1", true, Some(22), false),
                out(1, "eDP-1", true, Some(11), true),
            ],
            crtcs: vec![
                crtc(11, 1920, 180, 1920, 1080, 1),
                crtc(22, 0, 0, 2560, 1440, 2),
            ],
            modes: vec![
                RandRMode {
                    id: 1,
                    width: 1920,
                    height: 1080,
                    refresh_hz: None,
                },
                RandRMode {
                    id: 2,
                    width: 2560,
                    height: 1440,
                    refresh_hz: None,
                },
            ],
            screen_width: 3840,
            screen_height: 1620,
        };
        // Primary at raw (1920, 180); desktop (0, 0) is that origin.
        assert_eq!(raw_from_primary_relative(Point::new(0, 0), &snapshot), Point::new(1920, 180));
        assert_eq!(
            raw_from_primary_relative(Point::new(-100, 10), &snapshot),
            Point::new(1820, 190)
        );
        // No usable primary CRTC leaves the point unchanged.
        let empty = RandRSnapshot::default();
        assert_eq!(raw_from_primary_relative(Point::new(5, 7), &empty), Point::new(5, 7));
    }

    #[test]
    fn fixed_display_snapshot_has_bounds_scale_and_binding() {
        let snapshot = fixed_display_snapshot(":99", 1920, 1080);
        let geometry = geometry_from_randr(&snapshot);
        let primary = geometry.primary().unwrap();
        assert_eq!((primary.x, primary.y, primary.width, primary.height), (0, 0, 1920, 1080));
        assert_eq!(geometry.union(), Some(Rect::new(0, 0, 1920, 1080)));
        let (display_id, bounds, scale, known) = display_binding_fields(&snapshot);
        assert_eq!(display_id.as_deref(), Some("x11:screen::99"));
        assert_eq!(bounds, Some(Rect::new(0, 0, 1920, 1080)));
        assert!((scale - 1.0).abs() < f64::EPSILON);
        assert!(known);
        // Missing display geometry is explicit, never a zero-size fake output.
        let unavailable = LinuxNativeBackend::unavailable("DISPLAY is not set");
        assert!(!unavailable.is_available());
        assert!(unavailable.display_snapshot().is_err());
        assert!(unavailable.display_geometry().is_err());
    }

    #[test]
    fn primary_scale_uses_mode_width_and_rotation() {
        let mut snap = RandRSnapshot {
            outputs: vec![out(1, "eDP-1", true, Some(11), true)],
            crtcs: vec![crtc(11, 0, 0, 1920, 1080, 1)],
            modes: vec![RandRMode {
                id: 1,
                width: 3840,
                height: 2160,
                refresh_hz: None,
            }],
            screen_width: 1920,
            screen_height: 1080,
        };
        assert_eq!(snap.primary_scale(), 2.0);
        snap.crtcs[0].rotation_deg = 90;
        snap.crtcs[0].width = 1080;
        snap.crtcs[0].height = 1920;
        // Rotated 90°, physical width is mode height.
        assert_eq!(snap.primary_scale(), 2160.0 / 1080.0);
    }

    #[test]
    fn disconnected_outputs_and_missing_crtc_are_ignored() {
        let snapshot = RandRSnapshot {
            outputs: vec![
                out(1, "eDP-1", true, Some(11), false),
                out(2, "HDMI-1", false, Some(22), true),
                out(3, "DP-1", true, None, false),
            ],
            crtcs: vec![crtc(11, 100, 50, 1280, 720, 1), crtc(22, 0, 0, 800, 600, 1)],
            modes: vec![],
            screen_width: 1280,
            screen_height: 720,
        };
        let geometry = geometry_from_randr(&snapshot);
        assert_eq!(geometry.displays.len(), 1);
        assert_eq!(geometry.displays[0].name.as_deref(), Some("eDP-1"));
        assert_eq!((geometry.displays[0].x, geometry.displays[0].y), (0, 0));
    }

    #[test]
    fn proc_stat_parses_generation_with_spaces_and_parens_in_comm() {
        let stat = "4242 (Web Content (x)) S 1 4242 4242 0 -1 4194304 100 0 0 0 0 0 0 0 20 0 1 0 987654 1000 100";
        let ident = parse_proc_stat(4242, stat).unwrap();
        assert_eq!(ident.pid, 4242);
        assert_eq!(ident.generation, 987654);
        // PID reuse: same pid, different starttime => different generation.
        let reused = parse_proc_stat(4242, &stat.replace("987654", "999999")).unwrap();
        assert_ne!(ident.generation, reused.generation);
        assert!(parse_proc_stat(1, "no parens").is_none());
    }

    #[test]
    fn ewmh_window_properties_become_live_window() {
        let w = X11Window {
            id: 0x100,
            title: Some("Inbox".into()),
            class: Some("Thunderbird".into()),
            pid: Some(42),
            process_generation: Some(777),
            bounds: Some(Rect::new(10, 20, 800, 600)),
            mapped: true,
            minimized: false,
            override_redirect: false,
            input_shaped: true,
            window_type: Some("normal".into()),
            wm_state: vec![],
        };
        let live = w.to_live_window(true);
        assert_eq!(live.id, "x11:0x100");
        assert_eq!(live.app_name.as_deref(), Some("Thunderbird"));
        assert_eq!(live.app_pid, Some(42));
        assert_eq!(live.process_generation, Some(777));
        assert!(live.mapped);
        assert!(!live.override_redirect);
    }

    #[test]
    fn stacking_hit_test_reports_top_occluder() {
        let back = X11Window {
            id: 1,
            title: Some("Editor".into()),
            class: Some("Editor".into()),
            pid: Some(10),
            bounds: Some(Rect::new(0, 0, 500, 400)),
            mapped: true,
            ..Default::default()
        };
        let front = X11Window {
            id: 2,
            title: Some("Dialog".into()),
            class: Some("Updater".into()),
            pid: Some(20),
            bounds: Some(Rect::new(100, 100, 200, 100)),
            mapped: true,
            window_type: Some("dialog".into()),
            ..Default::default()
        };
        let active = window_id_string(2);
        let live = live_windows_from(&[back, front], Some(active.as_str()));
        let obs = DesktopObservation {
            backend: BACKEND_X11_NATIVE.into(),
            session_generation: 1,
            display_id: Some("x11:screen:eDP-1".into()),
            display_bounds: Some(Rect::new(0, 0, 1920, 1080)),
            display_scale: 1.0,
            coordinate_space_known: true,
            windows: live,
            windows_complete: true,
            active_window: Some("x11:0x2".into()),
            focus_window: None,
            active_app: Some("Updater".into()),
            active_pid: Some(20),
            process_generation: Some(1),
            error: None,
        };
        // Clear point in back window.
        assert_eq!(obs.hit_test(Point::new(10, 10), None), HitTestResult::ReachesTarget);
        // Covered point reports the front window as occluder.
        let target = crate::ActionTarget {
            point: Some(Point::new(150, 150)),
            element: None,
            app: Some("Editor".into()),
            snapshot: None,
        };
        match obs.hit_test(Point::new(150, 150), Some(&target)) {
            HitTestResult::InterceptedBy(o) => {
                assert_eq!(o.role, "dialog");
                assert_eq!(o.label.as_deref(), Some("Updater"));
                assert_eq!(o.bounds, Some(Rect::new(100, 100, 200, 100)));
            }
            other => panic!("expected intercepted, got {other:?}"),
        }
        // Not complete and no window at point => Unknown, never "clear".
        let mut incomplete = obs.clone();
        incomplete.windows.clear();
        incomplete.windows_complete = false;
        assert_eq!(incomplete.hit_test(Point::new(10, 10), None), HitTestResult::Unknown);
    }

    #[test]
    fn observation_binding_and_facts_carry_window_and_display() {
        let w = X11Window {
            id: 0x100,
            title: Some("Editor".into()),
            class: Some("Editor".into()),
            pid: Some(42),
            process_generation: Some(777),
            bounds: Some(Rect::new(100, 100, 800, 600)),
            mapped: true,
            ..Default::default()
        };
        let obs = DesktopObservation {
            backend: BACKEND_X11_NATIVE.into(),
            session_generation: 3,
            display_id: Some("x11:screen:eDP-1".into()),
            display_bounds: Some(Rect::new(0, 0, 1920, 1080)),
            display_scale: 2.0,
            coordinate_space_known: true,
            windows: live_windows_from(&[w], Some("x11:0x100")),
            windows_complete: true,
            active_window: Some("x11:0x100".into()),
            focus_window: Some("x11:0x100".into()),
            active_app: Some("Editor".into()),
            active_pid: Some(42),
            process_generation: Some(777),
            error: None,
        };
        let mut b = obs.binding(Some(9));
        assert_eq!(b.snapshot_id, Some(9));
        assert_eq!(b.backend.as_deref(), Some(BACKEND_X11_NATIVE));
        assert_eq!(b.session_generation, Some(3));
        assert_eq!(b.display_id.as_deref(), Some("x11:screen:eDP-1"));
        assert_eq!(b.display_scale, 2.0);
        assert_eq!(b.window_id.as_deref(), Some("x11:0x100"));
        assert_eq!(b.app_pid, Some(42));
        assert_eq!(b.process_generation, Some(777));
        assert_eq!(b.app_name.as_deref(), Some("Editor"));
        assert_eq!(b.window_bounds, Some(Rect::new(100, 100, 800, 600)));
        assert!(b.coordinate_space_known);
        b.observation_seq = 1;
        let facts = obs.facts(Some(b.clone()), 4, true, None);
        assert_eq!(facts.current_epoch, 4);
        assert!(facts.windows_complete);
        assert_eq!(facts.current_binding.as_ref(), Some(&b));
        assert_eq!(facts.windows.len(), 1);
    }

    #[test]
    fn unavailable_backend_reports_honestly_everywhere() {
        let backend = LinuxNativeBackend::unavailable("no DISPLAY in test");
        assert!(!backend.is_available());
        assert!(backend.display_geometry().is_err());
        let obs = backend.observe();
        assert_eq!(obs.backend, "unavailable");
        assert!(obs.error.is_some());
        assert!(!obs.windows_complete);
        assert_eq!(backend.hit_test(Point::new(0, 0), None), HitTestResult::Unknown);
        assert!(!backend.input_ready());
        let diag = backend.diagnostics();
        assert!(!diag.connected);
        assert_eq!(diag.error.as_deref(), Some("no DISPLAY in test"));
        let err = backend.text_mappable("hello").unwrap_err();
        assert!(err.contains("unavailable"));
    }

    fn test_atoms() -> WindowAtomSet {
        WindowAtomSet {
            net_active_window: 10,
            net_close_window: 11,
            net_wm_state: 12,
            net_wm_state_maximized_vert: 13,
            net_wm_state_maximized_horz: 14,
            wm_change_state: 15,
            net_moveresize_window: 16,
        }
    }

    fn live(id: &str, title: Option<&str>, app: Option<&str>) -> LiveWindow {
        LiveWindow {
            id: id.into(),
            title: title.map(str::to_string),
            role: Some("normal".into()),
            app_name: app.map(str::to_string),
            app_pid: None,
            process_generation: None,
            bounds: Some(Rect::new(0, 0, 400, 300)),
            mapped: true,
            minimized: false,
            override_redirect: false,
            input_shaped: true,
        }
    }

    #[test]
    fn ewmh_capabilities_fail_closed_without_manager_or_atoms() {
        let atoms = test_atoms();
        let no_ewmh = window_management_capabilities(false, &[10, 11, 12, 13, 14], &atoms);
        assert!(!no_ewmh.ewmh);
        assert!(
            !no_ewmh.activate && !no_ewmh.close && !no_ewmh.move_window && !no_ewmh.list_windows
        );
        assert!(no_ewmh.reason.is_some());
        assert!(!no_ewmh.supports(WindowOperation::Activate));

        let empty = window_management_capabilities(true, &[], &atoms);
        assert!(empty.ewmh);
        assert!(!empty.close && !empty.resize);
        assert!(empty.reason.as_deref().unwrap().contains("_NET_SUPPORTED"));

        // EWMH valid but only activate + state advertised.
        let partial = window_management_capabilities(true, &[10, 12], &atoms);
        assert!(partial.activate);
        assert!(partial.minimize);
        assert!(partial.move_window && partial.resize);
        assert!(!partial.close);
        assert!(!partial.maximize);
        let err = WindowActionError::unsupported(&WindowOperation::Close, "test reason");
        assert_eq!(err.code, WINDOW_ACTION_UNSUPPORTED);
        assert!(err.reason.contains("close_window"));

        let full = window_management_capabilities(true, &[10, 11, 12, 13, 14], &atoms);
        assert!(full.supports(WindowOperation::Activate));
        assert!(full.supports(WindowOperation::Close));
        assert!(full.supports(WindowOperation::Minimize));
        assert!(full.supports(WindowOperation::Maximize));
        assert!(full.supports(WindowOperation::Move { x: 1, y: 2 }));
        assert!(full.supports(WindowOperation::Resize { width: 10, height: 20 }));
        assert!(full.reason.is_none());
    }

    #[test]
    fn ewmh_message_data_matches_spec() {
        let atoms = test_atoms();
        assert_eq!(EwmhClientMessage::Activate.atom(&atoms), 10);
        assert_eq!(EwmhClientMessage::Activate.atom_name(), "_NET_ACTIVE_WINDOW");
        assert_eq!(EwmhClientMessage::Activate.data(&atoms), [2, 0, 0, 0, 0]);
        assert_eq!(EwmhClientMessage::Close.atom(&atoms), 11);
        assert_eq!(EwmhClientMessage::Close.data(&atoms), [0, 2, 0, 0, 0]);
        assert_eq!(EwmhClientMessage::Minimize.atom(&atoms), 15);
        assert_eq!(EwmhClientMessage::Minimize.atom_name(), "WM_CHANGE_STATE");
        assert_eq!(EwmhClientMessage::Minimize.data(&atoms), [3, 0, 0, 0, 0]);
        assert_eq!(EwmhClientMessage::Maximize.atom(&atoms), 12);
        assert_eq!(EwmhClientMessage::Maximize.data(&atoms), [1, 13, 14, 2, 0]);
        assert!(WindowOperation::Move { x: 1, y: 2 }
            .client_message()
            .is_none());
        assert!(WindowOperation::Resize { width: 3, height: 4 }
            .client_message()
            .is_none());
    }

    #[test]
    fn parse_window_id_accepts_prefixed_hex_and_decimal() {
        assert_eq!(parse_window_id("x11:0x100"), Some(0x100));
        assert_eq!(parse_window_id("0x1A"), Some(0x1a));
        assert_eq!(parse_window_id("256"), Some(256));
        assert_eq!(parse_window_id("  x11:0x2  "), Some(2));
        assert_eq!(parse_window_id("0x"), None);
        assert_eq!(parse_window_id("not-a-window"), None);
        assert_eq!(parse_window_id(""), None);
    }

    #[test]
    fn resolve_window_prefers_id_and_exact_name_and_refuses_ambiguity() {
        let windows = vec![
            live("x11:0x10", Some("Editor - Notes"), Some("Editor")),
            live("x11:0x20", Some("Editor - Draft"), Some("Editor")),
            live("x11:0x30", Some("Terminal"), Some("Terminal")),
        ];
        let by_id = resolve_window(&windows, "x11:0x20", false, false).unwrap();
        assert_eq!(by_id.id, "x11:0x20");
        let by_decimal = resolve_window(&windows, "32", false, false).unwrap();
        assert_eq!(by_decimal.id, "x11:0x20");
        let exact = resolve_window(&windows, "terminal", false, false).unwrap();
        assert_eq!(exact.id, "x11:0x30");
        // Two substring matches fail closed for mutations.
        let err = resolve_window(&windows, "editor", false, false).unwrap_err();
        assert_eq!(err.code, WINDOW_AMBIGUOUS);
        assert!(err.reason.contains("2 windows"));
        // Read-only resolution may take the first match.
        let first = resolve_window(&windows, "editor", false, true).unwrap();
        assert_eq!(first.id, "x11:0x10");
        // Name-only queries never accept a non-id match on the id path.
        let id_err = resolve_window(&windows, "Terminal", true, false).unwrap_err();
        assert_eq!(id_err.code, WINDOW_MISSING);
        let missing = resolve_window(&windows, "browser", false, false).unwrap_err();
        assert_eq!(missing.code, WINDOW_MISSING);
    }

    #[test]
    fn window_geometry_validation_and_conversion() {
        assert_eq!(
            window_geometry_change(WindowOperation::Move { x: -50, y: 75 }).unwrap(),
            Some(WindowGeometryChange {
                x: Some(-50),
                y: Some(75),
                width: None,
                height: None,
            })
        );
        assert_eq!(
            window_geometry_change(WindowOperation::Resize { width: 800, height: 600 }).unwrap(),
            Some(WindowGeometryChange {
                x: None,
                y: None,
                width: Some(800),
                height: Some(600),
            })
        );
        assert_eq!(window_geometry_change(WindowOperation::Close).unwrap(), None);
        assert_eq!(
            WindowOperation::Resize { width: 0, height: 100 }
                .validate()
                .unwrap_err()
                .code,
            INVALID_WINDOW_GEOMETRY
        );
        assert_eq!(
            WindowOperation::Resize {
                width: MAX_WINDOW_DIMENSION + 1,
                height: 100
            }
            .validate()
            .unwrap_err()
            .code,
            INVALID_WINDOW_GEOMETRY
        );
        assert!(WindowOperation::Move {
            x: MAX_WINDOW_COORDINATE + 1,
            y: 0
        }
        .validate()
        .is_err());
        assert!(WindowOperation::Move {
            x: -MAX_WINDOW_COORDINATE,
            y: MAX_WINDOW_COORDINATE
        }
        .validate()
        .is_ok());
    }

    #[test]
    fn unavailable_backend_window_management_fails_closed() {
        let backend = LinuxNativeBackend::unavailable("no DISPLAY in test");
        let err = backend.window_capabilities().unwrap_err();
        assert_eq!(err.code, crate::platform_linux::preflight::PROVIDER_UNAVAILABLE);
        assert!(err.reason.contains("no DISPLAY"));
        let mutate = backend
            .mutate_window("Terminal", WindowOperation::Activate, false)
            .unwrap_err();
        assert_eq!(mutate.code, crate::platform_linux::preflight::PROVIDER_UNAVAILABLE);
    }
}
