//! Pure pre-dispatch preflight evaluator for the native Windows adapter.
//!
//! Every check is ordered and fail-closed: an unknown foreground, missing hit
//! test, unknown input desktop, unverified generation or unknown display scale
//! refuses instead of assuming the plan still holds. The live OS state is
//! modelled in [`LiveDesktop`] so the evaluator and its refusal codes are
//! fully testable on any host; [`crate::platform_windows::win32`] fills the
//! same shape from Win32 on Windows.

use crate::platform_windows::capture::VirtualDesktop;
use crate::platform_windows::root::WindowIdentity;
use crate::types::{
    CleanupState, ClickTarget, DesktopAction, ObservationBinding as CanonicalObservationBinding,
    Occluder, Point, PreflightRefusal, PreflightRefusalCode,
    PreflightRequest as CanonicalPreflightRequest, PreflightVerdict as CanonicalPreflightVerdict,
    Rect, Rung, Tri,
};

/// Observations older than this are stale even if the sequence matches.
pub const MAX_OBSERVATION_AGE_MS: u64 = 30_000;
/// Tolerance when comparing per-monitor DPI scales.
pub const SCALE_EPSILON: f32 = 0.01;

/// Which desktop the input queue is attached to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputDesktopKind {
    Interactive { name: String },
    Secure { name: String },
    Locked,
    Unknown { detail: String },
}

impl InputDesktopKind {
    pub fn default_interactive() -> Self {
        Self::Interactive {
            name: "WinSta0\\Default".to_string(),
        }
    }

    pub fn secure(name: impl Into<String>) -> Self {
        Self::Secure { name: name.into() }
    }

    /// Whether this is the ordinary interactive desktop. A non-default
    /// interactive-named desktop (for example `WinSta0\Winlogon`) is not the
    /// user's desktop and fails closed as secure.
    pub fn is_interactive(&self) -> bool {
        match self {
            Self::Interactive { name } => {
                name.eq_ignore_ascii_case("WinSta0\\Default")
                    || name.eq_ignore_ascii_case("Default")
                    || name.eq_ignore_ascii_case("WinSta0")
            }
            _ => false,
        }
    }

    pub fn describe(&self) -> String {
        match self {
            Self::Interactive { name } => format!("input desktop is {name}"),
            Self::Secure { name } => format!("secure desktop is active ({name})"),
            Self::Locked => "the lock screen is active".to_string(),
            Self::Unknown { detail } => format!("input desktop is unknown ({detail})"),
        }
    }
}

/// Accessibility / screen input permission state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PermissionState {
    Granted,
    Denied(String),
    Unknown,
}

impl PermissionState {
    pub fn is_granted(&self) -> bool {
        matches!(self, Self::Granted)
    }

    pub fn describe(&self) -> String {
        match self {
            Self::Granted => "granted".to_string(),
            Self::Denied(detail) => format!("denied ({detail})"),
            Self::Unknown => "unknown".to_string(),
        }
    }
}

/// Live state of the window the action targets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveWindow {
    pub identity: WindowIdentity,
    pub window_token: Option<String>,
    pub window_generation: Option<u64>,
    pub bounds: Rect,
    pub visible: bool,
    pub minimized: bool,
    pub app_name: Option<String>,
}

impl LiveWindow {
    pub fn new(identity: WindowIdentity, bounds: Rect) -> Self {
        Self {
            identity,
            window_token: None,
            window_generation: None,
            bounds,
            visible: true,
            minimized: false,
            app_name: None,
        }
    }

    pub fn with_token(mut self, token: impl Into<String>) -> Self {
        self.window_token = Some(token.into());
        self
    }

    pub fn with_window_generation(mut self, generation: Option<u64>) -> Self {
        self.window_generation = generation;
        self
    }

    pub fn with_app_name(mut self, name: impl Into<String>) -> Self {
        self.app_name = Some(name.into());
        self
    }

    pub fn describe(&self) -> String {
        format!(
            "hwnd=0x{:x} pid={} generation={}",
            self.identity.hwnd, self.identity.pid, self.identity.process_generation
        )
    }
}

/// The focused control/window, when one is established.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FocusTarget {
    pub window: WindowIdentity,
    pub token: Option<String>,
}

/// WindowFromPoint result for a screen point.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HitTestInfo {
    pub point: Point,
    /// What WindowFromPoint returned (may be a child HWND).
    pub hit: Option<WindowIdentity>,
    /// The root ancestor of `hit`.
    pub root: Option<WindowIdentity>,
}

impl HitTestInfo {
    pub fn same_point_and_window(&self, point: Point, window: &WindowIdentity) -> bool {
        self.point == point
            && (self.hit.is_some_and(|hit| hit.is_same_lifetime(window))
                || self.root.is_some_and(|root| root.is_same_lifetime(window)))
    }
}

/// Live immutable semantic element snapshot for a token.
#[derive(Debug, Clone, PartialEq)]
pub struct LiveElement {
    pub token: String,
    pub look_id: String,
    pub worker_generation: u64,
    pub window: WindowIdentity,
    pub bounds: Rect,
    pub role: String,
    pub label: Option<String>,
    pub enabled: Tri,
    pub sensitive: bool,
}

/// Snapshot of the live desktop facts a preflight needs.
#[derive(Debug, Clone, PartialEq)]
pub struct LiveDesktop {
    pub session_id: Option<String>,
    pub connected: bool,
    pub input_desktop: InputDesktopKind,
    pub permission: PermissionState,
    pub backend_available: bool,
    pub backend_detail: Option<String>,
    pub input_ready: bool,
    pub cleanup: CleanupState,
    pub desktop: Option<VirtualDesktop>,
    pub now_ms: u64,
    pub current_observation_seq: Option<u64>,
    pub target_window: Option<LiveWindow>,
    pub foreground: Option<WindowIdentity>,
    pub focused: Option<FocusTarget>,
    pub hit_test: Option<HitTestInfo>,
    /// Window that the live hit test found over the target point, when known.
    pub hit_occluder: Option<Occluder>,
    pub target_element: Option<LiveElement>,
    pub sensitive_screen: bool,
}

impl LiveDesktop {
    /// A baseline healthy desktop with the given geometry. Tests and the
    /// adapter mutate the fields they want to change.
    pub fn baseline(desktop: VirtualDesktop) -> Self {
        Self {
            session_id: None,
            connected: true,
            input_desktop: InputDesktopKind::default_interactive(),
            permission: PermissionState::Granted,
            backend_available: true,
            backend_detail: None,
            input_ready: true,
            cleanup: CleanupState::NotNeeded,
            desktop: Some(desktop),
            now_ms: 0,
            current_observation_seq: None,
            target_window: None,
            foreground: None,
            focused: None,
            hit_test: None,
            hit_occluder: None,
            target_element: None,
            sensitive_screen: false,
        }
    }
}

/// Platform-local observation view consumed by the Windows evaluator.
///
/// The canonical [`CanonicalObservationBinding`] keeps an optional backend
/// name and a numeric display scale; the Windows evaluator keeps those
/// opinionated shapes so its refusal checks stay explicit. Conversion at the
/// adapter boundary preserves every safety fact.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ObservationBinding {
    pub snapshot_id: Option<u64>,
    pub observation_seq: u64,
    pub backend: String,
    pub app_pid: Option<u32>,
    pub app_name: Option<String>,
    pub process_generation: Option<u64>,
    pub window_token: Option<String>,
    pub window_generation: Option<u64>,
    pub window_bounds: Option<Rect>,
    pub display_id: Option<String>,
    pub display_bounds: Option<Rect>,
    pub display_scale: Option<f32>,
    pub captured_at_ms: Option<u64>,
    pub coordinate_space_known: bool,
}

impl ObservationBinding {
    pub fn new(backend: impl Into<String>, observation_seq: u64) -> Self {
        Self {
            backend: backend.into(),
            observation_seq,
            ..Self::default()
        }
    }

    pub fn with_snapshot(mut self, snapshot_id: u64) -> Self {
        self.snapshot_id = Some(snapshot_id);
        self
    }

    pub fn with_app(
        mut self,
        pid: u32,
        name: impl Into<String>,
        process_generation: Option<u64>,
    ) -> Self {
        self.app_pid = Some(pid);
        self.app_name = Some(name.into());
        self.process_generation = process_generation;
        self
    }

    pub fn with_window(
        mut self,
        token: impl Into<String>,
        generation: Option<u64>,
        bounds: Option<Rect>,
    ) -> Self {
        self.window_token = Some(token.into());
        self.window_generation = generation;
        self.window_bounds = bounds;
        self
    }

    pub fn with_display(
        mut self,
        id: impl Into<String>,
        bounds: Option<Rect>,
        scale: Option<f32>,
    ) -> Self {
        self.display_id = Some(id.into());
        self.display_bounds = bounds;
        self.display_scale = scale;
        self
    }

    pub fn with_captured_at_ms(mut self, ms: u64) -> Self {
        self.captured_at_ms = Some(ms);
        self
    }

    pub fn with_coordinate_space_known(mut self, known: bool) -> Self {
        self.coordinate_space_known = known;
        self
    }

    pub(crate) fn from_canonical(binding: &CanonicalObservationBinding) -> Self {
        let has_display = binding.display_id.is_some() || binding.display_bounds.is_some();
        Self {
            snapshot_id: binding.snapshot_id,
            observation_seq: binding.observation_seq,
            backend: binding.backend.clone().unwrap_or_default(),
            app_pid: binding.app_pid.map(|pid| pid.max(0) as u32),
            app_name: binding.app_name.clone(),
            process_generation: binding.process_generation,
            window_token: binding
                .window_hwnd_token
                .clone()
                .or_else(|| binding.window_id.clone()),
            window_generation: binding.window_generation,
            window_bounds: binding.window_bounds,
            display_id: binding.display_id.clone(),
            display_bounds: binding.display_bounds,
            display_scale: has_display.then_some(binding.display_scale as f32),
            captured_at_ms: (binding.captured_at_ms > 0).then_some(binding.captured_at_ms),
            coordinate_space_known: binding.coordinate_space_known,
        }
    }
}

/// Platform-local preflight request consumed by the Windows evaluator.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PreflightRequest {
    pub session_id: Option<String>,
    pub action: String,
    pub observation: Option<ObservationBinding>,
    pub target_point: Option<Point>,
    pub target_bounds: Option<Rect>,
    pub target_role: Option<String>,
    pub target_label: Option<String>,
    pub target_token: Option<String>,
    pub requires_pointer_hit: bool,
    pub requires_visibility: bool,
    pub sensitive: bool,
}

impl PreflightRequest {
    pub fn new(action: impl Into<String>) -> Self {
        Self {
            action: action.into(),
            ..Self::default()
        }
    }

    pub(crate) fn from_canonical(request: &CanonicalPreflightRequest) -> Self {
        let (target_point, target_bounds, target_role, target_label, target_token) =
            match request.target.as_ref() {
                Some(target) => (
                    target.point,
                    target.element.as_ref().and_then(|element| element.bounds),
                    target.element.as_ref().map(|element| element.role.clone()),
                    target
                        .element
                        .as_ref()
                        .and_then(|element| element.label.clone()),
                    target.element.as_ref().map(|element| element.id.clone()),
                ),
                None => (None, None, None, None, None),
            };
        // A bare pointer move carries its destination only in the action;
        // coordinate clicks/scrolls/drags normally arrive with a canonical
        // target, but fall back to the action's point when a caller omitted
        // it so the native evaluator still checks the right pixel.
        let target_point = target_point.or(match &request.action {
            DesktopAction::PointerMove { to } => Some(*to),
            DesktopAction::Click {
                target: ClickTarget::Coordinate(point),
                ..
            }
            | DesktopAction::DoubleClick {
                target: ClickTarget::Coordinate(point),
                ..
            }
            | DesktopAction::Hover {
                target: ClickTarget::Coordinate(point),
            }
            | DesktopAction::Scroll {
                target: ClickTarget::Coordinate(point),
                ..
            }
            | DesktopAction::Drag {
                from: ClickTarget::Coordinate(point),
                ..
            }
            | DesktopAction::Type {
                target: Some(ClickTarget::Coordinate(point)),
                ..
            } => Some(*point),
            _ => None,
        });
        let pointer_action =
            matches!(
                request.action,
                DesktopAction::Click { .. }
                    | DesktopAction::DoubleClick { .. }
                    | DesktopAction::Hover { .. }
                    | DesktopAction::PointerMove { .. }
                    | DesktopAction::Scroll { .. }
                    | DesktopAction::Drag { .. }
            ) || matches!(request.action, DesktopAction::Type { target: Some(_), .. });
        let requires_visibility = matches!(
            request.action,
            DesktopAction::Click { .. }
                | DesktopAction::DoubleClick { .. }
                | DesktopAction::Hover { .. }
                | DesktopAction::Type { .. }
                | DesktopAction::KeyPress { .. }
                | DesktopAction::Scroll { .. }
                | DesktopAction::Drag { .. }
        );
        let rung = request.rung.unwrap_or(Rung::Pixel);
        Self {
            session_id: request.session_id.clone(),
            action: win_action_name(&request.action).to_string(),
            observation: request
                .binding
                .as_ref()
                .map(ObservationBinding::from_canonical),
            target_point,
            target_bounds,
            target_role,
            target_label,
            target_token,
            requires_pointer_hit: pointer_action && matches!(rung, Rung::Pixel | Rung::Keyboard),
            requires_visibility,
            sensitive: request.sensitive,
        }
    }
}

/// Outcome of the platform-local preflight evaluator.
#[derive(Debug, Clone, PartialEq)]
pub enum PreflightVerdict {
    Proceed,
    Refuse(PreflightRefusal),
}

impl PreflightVerdict {
    pub(crate) fn into_canonical(self) -> CanonicalPreflightVerdict {
        match self {
            Self::Proceed => CanonicalPreflightVerdict::Proceed,
            Self::Refuse(refusal) => CanonicalPreflightVerdict::Refused(refusal),
        }
    }

    pub fn refusal(&self) -> Option<&PreflightRefusal> {
        match self {
            Self::Refuse(refusal) => Some(refusal),
            Self::Proceed => None,
        }
    }
}

fn refuse(code: PreflightRefusalCode, detail: impl Into<String>) -> PreflightVerdict {
    PreflightVerdict::Refuse(PreflightRefusal::new(code, detail))
}

fn describe_rect(rect: Rect) -> String {
    format!("({},{}) {}x{}", rect.x, rect.y, rect.width, rect.height)
}

fn requires_observation(request: &PreflightRequest) -> bool {
    request.requires_pointer_hit
        || request.requires_visibility
        || request.target_token.is_some()
        || request.target_bounds.is_some()
        || request.target_role.is_some()
        || request.target_label.is_some()
}

fn win_action_name(action: &DesktopAction) -> &'static str {
    match action {
        DesktopAction::Click { .. } => "click",
        DesktopAction::DoubleClick { .. } => "double_click",
        DesktopAction::Hover { .. } => "hover",
        DesktopAction::PointerMove { .. } => "pointer_move",
        DesktopAction::Type { .. } => "type",
        DesktopAction::KeyPress { .. } => "key_press",
        DesktopAction::Scroll { .. } => "scroll",
        DesktopAction::Drag { .. } => "drag",
        _ => "other",
    }
}

fn is_keyboard_action(action: &str) -> bool {
    matches!(action, "type" | "key_press")
}

fn display_index(desktop: &VirtualDesktop, id: &str) -> Option<usize> {
    desktop
        .geometry
        .displays
        .iter()
        .enumerate()
        .find(|(index, display)| {
            display.name.as_deref() == Some(id) || desktop.display_id(*index) == id
        })
        .map(|(index, _)| index)
}

fn display_for_bounds(desktop: &VirtualDesktop, bounds: Rect) -> Option<usize> {
    desktop
        .geometry
        .displays
        .iter()
        .position(|display| display.rect() == bounds)
}

#[allow(clippy::result_large_err)]
fn validate_observation_display(
    desktop: &VirtualDesktop,
    observation: &ObservationBinding,
    request: &PreflightRequest,
) -> Result<(), PreflightRefusal> {
    if request.requires_pointer_hit && !observation.coordinate_space_known {
        return Err(PreflightRefusal::new(
            PreflightRefusalCode::GeometryChanged,
            "coordinate space of the observation is unknown",
        ));
    }
    if let Some(id) = observation.display_id.as_deref() {
        let Some(index) = display_index(desktop, id) else {
            return Err(PreflightRefusal::new(
                PreflightRefusalCode::GeometryChanged,
                format!("observed display {id} is no longer attached"),
            ));
        };
        let display = &desktop.geometry.displays[index];
        if let Some(bounds) = observation.display_bounds {
            if display.rect() != bounds {
                return Err(PreflightRefusal::new(
                    PreflightRefusalCode::GeometryChanged,
                    format!(
                        "display {id} moved or resized (observed {}, now {})",
                        describe_rect(bounds),
                        describe_rect(display.rect())
                    ),
                ));
            }
        }
        if let Some(scale) = observation.display_scale {
            match desktop.scale_for_display(index) {
                Some(current) if (current - scale).abs() <= SCALE_EPSILON => {}
                Some(current) => {
                    return Err(PreflightRefusal::new(
                        PreflightRefusalCode::GeometryChanged,
                        format!("display {id} scale changed (observed {scale}, now {current})"),
                    ));
                }
                None => {
                    return Err(PreflightRefusal::new(
                        PreflightRefusalCode::GeometryChanged,
                        format!("display {id} scale is unknown"),
                    ));
                }
            }
        }
        if desktop.mixed_dpi && request.requires_pointer_hit && observation.display_scale.is_none()
        {
            return Err(PreflightRefusal::new(
                PreflightRefusalCode::GeometryChanged,
                "mixed-DPI desktop needs the target display's scale in the observation",
            ));
        }
    } else if let Some(bounds) = observation.display_bounds {
        let Some(index) = display_for_bounds(desktop, bounds) else {
            return Err(PreflightRefusal::new(
                PreflightRefusalCode::GeometryChanged,
                format!(
                    "observed display bounds {} match no attached display",
                    describe_rect(bounds)
                ),
            ));
        };
        if let Some(scale) = observation.display_scale {
            match desktop.scale_for_display(index) {
                Some(current) if (current - scale).abs() <= SCALE_EPSILON => {}
                Some(current) => {
                    return Err(PreflightRefusal::new(
                        PreflightRefusalCode::GeometryChanged,
                        format!(
                            "observed display scale {scale} does not match current scale {current}"
                        ),
                    ));
                }
                None => {
                    return Err(PreflightRefusal::new(
                        PreflightRefusalCode::GeometryChanged,
                        "observed display scale is unknown",
                    ));
                }
            }
        }
        if desktop.mixed_dpi && request.requires_pointer_hit && observation.display_scale.is_none()
        {
            return Err(PreflightRefusal::new(
                PreflightRefusalCode::GeometryChanged,
                "mixed-DPI desktop needs the target display's scale in the observation",
            ));
        }
    } else if desktop.mixed_dpi && request.requires_pointer_hit {
        return Err(PreflightRefusal::new(
            PreflightRefusalCode::GeometryChanged,
            "mixed-DPI desktop observation has no display identity or scale",
        ));
    }
    Ok(())
}

/// Evaluate a preflight request against the live desktop facts in order.
pub fn evaluate_preflight(request: &PreflightRequest, live: &LiveDesktop) -> PreflightVerdict {
    // 1. Session ownership.
    if let Some(expected) = request.session_id.as_deref() {
        match live.session_id.as_deref() {
            Some(actual) if actual == expected => {}
            Some(actual) => {
                return refuse(
                    PreflightRefusalCode::WrongSession,
                    format!("session {expected} does not own live session {actual}"),
                );
            }
            None => {
                return refuse(
                    PreflightRefusalCode::WrongSession,
                    "live desktop session is unknown",
                );
            }
        }
    }
    if !live.connected {
        return refuse(PreflightRefusalCode::WrongSession, "the desktop session is disconnected");
    }

    // 2. Input desktop / secure desktop / lock screen.
    if !live.input_desktop.is_interactive() {
        return refuse(PreflightRefusalCode::SecureDesktop, live.input_desktop.describe());
    }

    // 3. Permission. An integrity-level mismatch is UIPI specifically, not a
    // generic permission problem: the caller cannot fix it by granting access
    // to its own process, it must stop targeting the elevated window.
    if !live.permission.is_granted() {
        let code = match &live.permission {
            PermissionState::Denied(detail)
                if detail.to_ascii_lowercase().contains("uipi")
                    || detail.to_ascii_lowercase().contains("integrity") =>
            {
                PreflightRefusalCode::UipiDenied
            }
            _ => PreflightRefusalCode::PermissionUnavailable,
        };
        return refuse(
            code,
            format!("input/accessibility permission is {}", live.permission.describe()),
        );
    }

    // 4. Native backend and display geometry.
    if !live.backend_available {
        return refuse(
            PreflightRefusalCode::BackendUnavailable,
            live.backend_detail
                .clone()
                .unwrap_or_else(|| "native backend unavailable".to_string()),
        );
    }
    let Some(desktop) = live.desktop.as_ref() else {
        return refuse(
            PreflightRefusalCode::BackendUnavailable,
            "virtual desktop geometry is unavailable",
        );
    };

    // 5. Held-input cleanup and readiness.
    if live.cleanup.blocks_new_input() || !live.input_ready {
        return refuse(
            PreflightRefusalCode::InputNotReady,
            format!(
                "input cleanup is {} and adapter ready={}",
                live.cleanup.as_str(),
                live.input_ready
            ),
        );
    }

    // 6. Observation presence, sequence and age.
    let needs_obs = requires_observation(request);
    let observation = request.observation.as_ref();
    if observation.is_none() && needs_obs {
        return refuse(
            PreflightRefusalCode::StaleObservation,
            "action requires an observation binding, none was recorded",
        );
    }
    if let Some(observation) = observation {
        if observation.observation_seq == 0 {
            return refuse(PreflightRefusalCode::StaleObservation, "observation sequence is unset");
        }
        if let Some(current) = live.current_observation_seq {
            if observation.observation_seq != current {
                return refuse(
                    PreflightRefusalCode::StaleObservation,
                    format!(
                        "observation {} is stale; current observation is {current}",
                        observation.observation_seq
                    ),
                );
            }
        }
        match observation.captured_at_ms {
            Some(captured) => {
                if live.now_ms.saturating_sub(captured) > MAX_OBSERVATION_AGE_MS
                    || live.now_ms < captured
                {
                    return refuse(
                        PreflightRefusalCode::StaleObservation,
                        format!(
                            "observation captured at {captured}ms is stale at {}ms",
                            live.now_ms
                        ),
                    );
                }
            }
            None if needs_obs => {
                return refuse(
                    PreflightRefusalCode::StaleObservation,
                    "observation capture time is unknown",
                );
            }
            None => {}
        }
    }

    // 7. Sensitive screen / explicitly sensitive request / sensitive element.
    if request.sensitive {
        return refuse(
            PreflightRefusalCode::TargetSensitive,
            "the action was classified as sensitive",
        );
    }
    if live.sensitive_screen {
        return refuse(PreflightRefusalCode::TargetSensitive, "the current screen is sensitive");
    }
    if live
        .target_element
        .as_ref()
        .is_some_and(|element| element.sensitive)
    {
        return refuse(
            PreflightRefusalCode::TargetSensitive,
            "the target element is password/protected",
        );
    }

    // 8. Target window must exist when the plan targets one.
    let obs_references_window = observation.is_some_and(|observation| {
        observation.window_token.is_some()
            || observation.window_generation.is_some()
            || observation.window_bounds.is_some()
            || observation.app_pid.is_some()
    });
    let target_window = match live.target_window.as_ref() {
        Some(window) => Some(window),
        None if needs_obs || obs_references_window => {
            return refuse(
                PreflightRefusalCode::TargetMissing,
                "the target window no longer exists",
            );
        }
        None => None,
    };

    // 9. Window identity: process generation, token and app name.
    if let (Some(observation), Some(window)) = (observation, target_window) {
        if let Some(pid) = observation.app_pid {
            if pid != window.identity.pid {
                return refuse(
                    PreflightRefusalCode::StaleObservation,
                    format!(
                        "observed PID {pid} but the window now belongs to PID {}",
                        window.identity.pid
                    ),
                );
            }
        }
        if let Some(generation) = observation.process_generation {
            if generation != window.identity.process_generation {
                return refuse(
                    PreflightRefusalCode::StaleObservation,
                    format!(
                        "observed process generation {generation}, current is {}",
                        window.identity.process_generation
                    ),
                );
            }
        }
        if let Some(generation) = observation.window_generation {
            match window.window_generation {
                Some(current) if current == generation => {}
                Some(current) => {
                    return refuse(
                        PreflightRefusalCode::StaleObservation,
                        format!("observed window generation {generation}, current is {current}"),
                    );
                }
                None => {
                    return refuse(
                        PreflightRefusalCode::StaleObservation,
                        "current window identity has no window generation",
                    );
                }
            }
        }
        if let Some(token) = observation.window_token.as_deref() {
            match window.window_token.as_deref() {
                Some(current) if current == token => {}
                Some(current) => {
                    return refuse(
                        PreflightRefusalCode::StaleObservation,
                        format!("observed window token {token}, current is {current}"),
                    );
                }
                None => {
                    return refuse(
                        PreflightRefusalCode::StaleObservation,
                        "current target window has no opaque token",
                    );
                }
            }
        }
        if let (Some(observed_name), Some(current_name)) =
            (observation.app_name.as_deref(), window.app_name.as_deref())
        {
            if !observed_name.eq_ignore_ascii_case(current_name) {
                return refuse(
                    PreflightRefusalCode::StaleObservation,
                    format!(
                        "observed app {observed_name}, current window belongs to {current_name}"
                    ),
                );
            }
        }
    }

    // 10. Geometry: display identity/scale/coordinate space and window bounds.
    if let Some(observation) = observation {
        if let Err(refusal) = validate_observation_display(desktop, observation, request) {
            return PreflightVerdict::Refuse(refusal);
        }
        if let (Some(observed_bounds), Some(window)) = (observation.window_bounds, target_window) {
            if observed_bounds != window.bounds {
                return refuse(
                    PreflightRefusalCode::GeometryChanged,
                    format!(
                        "target window moved or resized (observed {}, now {})",
                        describe_rect(observed_bounds),
                        describe_rect(window.bounds)
                    ),
                );
            }
        }
    }

    // 11. Minimized or hidden window.
    if let Some(window) = target_window {
        if window.minimized {
            return refuse(
                PreflightRefusalCode::Minimized,
                format!("target window {} is minimized", window.describe()),
            );
        }
        if !window.visible {
            return refuse(
                PreflightRefusalCode::Minimized,
                format!("target window {} is hidden", window.describe()),
            );
        }
    }

    // 12. Semantic target: exact token, look identity, bounds, role and label.
    let wants_element = request.target_token.is_some()
        || request.target_role.is_some()
        || request.target_label.is_some()
        || request.target_bounds.is_some();
    if wants_element {
        let Some(element) = live.target_element.as_ref() else {
            return refuse(
                PreflightRefusalCode::TargetMissing,
                "semantic target is not in the current look",
            );
        };
        if let Some(window) = target_window {
            if !element.window.is_same_lifetime(&window.identity) {
                return refuse(
                    PreflightRefusalCode::StaleObservation,
                    "semantic target belongs to a different window identity",
                );
            }
        }
        if let Some(token) = request.target_token.as_deref() {
            if token != element.token {
                return refuse(
                    PreflightRefusalCode::TargetMissing,
                    format!(
                        "element token {token} is not the current look's element {}",
                        element.token
                    ),
                );
            }
        }
        if let Some(role) = request.target_role.as_deref() {
            if !role.eq_ignore_ascii_case(&element.role) {
                return refuse(
                    PreflightRefusalCode::TargetMissing,
                    format!("target role is now {}, expected {role}", element.role),
                );
            }
        }
        if let Some(label) = request.target_label.as_deref() {
            if element.label.as_deref() != Some(label) {
                return refuse(
                    PreflightRefusalCode::TargetMissing,
                    format!("target label is now {:?}, expected {label}", element.label),
                );
            }
        }
        if let Some(bounds) = request.target_bounds {
            if bounds != element.bounds {
                return refuse(
                    PreflightRefusalCode::GeometryChanged,
                    format!(
                        "element bounds changed (observed {}, now {})",
                        describe_rect(bounds),
                        describe_rect(element.bounds)
                    ),
                );
            }
        }
        if element.enabled == Tri::Known(false) {
            return refuse(PreflightRefusalCode::TargetMissing, "target element is disabled");
        }
    }

    // 13. Pointer target must be on the live virtual desktop and in target.
    if request.requires_pointer_hit {
        let Some(point) = request.target_point else {
            return refuse(
                PreflightRefusalCode::TargetMissing,
                "pointer action has no target point",
            );
        };
        if !desktop.contains(point.x, point.y) {
            return refuse(
                PreflightRefusalCode::TargetMissing,
                format!(
                    "target point ({},{}) is outside the virtual desktop {}",
                    point.x,
                    point.y,
                    describe_rect(desktop.bounds)
                ),
            );
        }
        if let Some(bounds) = request.target_bounds {
            if !bounds.contains(point.x, point.y) {
                return refuse(
                    PreflightRefusalCode::GeometryChanged,
                    format!(
                        "target point ({},{}) is outside target bounds {}",
                        point.x,
                        point.y,
                        describe_rect(bounds)
                    ),
                );
            }
        }
        if let Some(window) = target_window {
            if !window.bounds.contains(point.x, point.y) {
                return refuse(
                    PreflightRefusalCode::GeometryChanged,
                    format!(
                        "target point ({},{}) is outside the target window {}",
                        point.x,
                        point.y,
                        describe_rect(window.bounds)
                    ),
                );
            }
        }
        if desktop.mixed_dpi {
            match desktop.scale_at(point) {
                Some(current) => {
                    if let Some(observed) = observation.and_then(|obs| obs.display_scale) {
                        if (current - observed).abs() > SCALE_EPSILON {
                            return refuse(
                                PreflightRefusalCode::GeometryChanged,
                                format!(
                                    "point is on a {current}x display but observation assumed {observed}x"
                                ),
                            );
                        }
                    } else {
                        return refuse(
                            PreflightRefusalCode::GeometryChanged,
                            "display scale at the target point is unverified",
                        );
                    }
                }
                None => {
                    return refuse(
                        PreflightRefusalCode::GeometryChanged,
                        "display scale at the target point is unknown",
                    );
                }
            }
        }
    }

    // 14. Foreground and keyboard focus.
    let needs_foreground = request.requires_pointer_hit || is_keyboard_action(&request.action);
    if needs_foreground {
        if let Some(window) = target_window {
            match live.foreground {
                Some(foreground) if foreground.is_same_lifetime(&window.identity) => {}
                Some(foreground) => {
                    return refuse(
                        PreflightRefusalCode::FocusChanged,
                        format!(
                            "foreground is hwnd=0x{:x} pid={}, not target {}",
                            foreground.hwnd,
                            foreground.pid,
                            window.describe()
                        ),
                    );
                }
                None => {
                    return refuse(
                        PreflightRefusalCode::FocusChanged,
                        "foreground window is unknown",
                    );
                }
            }
            if is_keyboard_action(&request.action) {
                match live.focused.as_ref() {
                    Some(focused) if focused.window.is_same_lifetime(&window.identity) => {}
                    Some(focused) => {
                        return refuse(
                            PreflightRefusalCode::FocusChanged,
                            format!(
                                "keyboard focus is in hwnd=0x{:x} pid={}, not target {}",
                                focused.window.hwnd,
                                focused.window.pid,
                                window.describe()
                            ),
                        );
                    }
                    None => {
                        return refuse(
                            PreflightRefusalCode::FocusChanged,
                            "keyboard focus is unknown",
                        );
                    }
                }
            }
        }
    }

    // 15. Hit test / occlusion for pointer actions.
    if request.requires_pointer_hit {
        if let (Some(window), Some(point)) = (target_window, request.target_point) {
            match live.hit_test.as_ref() {
                None => {
                    return refuse(
                        PreflightRefusalCode::Occluded,
                        "WindowFromPoint hit test is unavailable",
                    );
                }
                Some(hit) => {
                    if hit.point != point {
                        return refuse(
                            PreflightRefusalCode::Occluded,
                            format!(
                                "hit test was for ({},{}), not target ({},{})",
                                hit.point.x, hit.point.y, point.x, point.y
                            ),
                        );
                    }
                    if !hit.same_point_and_window(point, &window.identity) {
                        let described = hit
                            .root
                            .or(hit.hit)
                            .map(|identity| {
                                format!(
                                    "hwnd=0x{:x} pid={} gen={}",
                                    identity.hwnd, identity.pid, identity.process_generation
                                )
                            })
                            .unwrap_or_else(|| "nothing".to_string());
                        let refusal = PreflightRefusal::new(
                            PreflightRefusalCode::Occluded,
                            format!(
                                "target point is covered by {described}, not target {}",
                                window.describe()
                            ),
                        );
                        let refusal = match live.hit_occluder.clone() {
                            Some(occluder) => refusal.with_occluder(occluder),
                            None => refusal,
                        };
                        return PreflightVerdict::Refuse(refusal);
                    }
                }
            }
        }
    }

    PreflightVerdict::Proceed
}

/// Evaluate a canonical preflight request against live Windows desktop facts.
pub fn evaluate_canonical_preflight(
    request: &CanonicalPreflightRequest,
    live: &LiveDesktop,
) -> CanonicalPreflightVerdict {
    evaluate_preflight(&PreflightRequest::from_canonical(request), live).into_canonical()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::display::{DisplayGeometry, DisplayInfo};
    use crate::platform_windows::capture::MonitorScale;

    fn sample_desktop() -> VirtualDesktop {
        let geometry = DisplayGeometry::new(vec![
            DisplayInfo::new(0, 0, 1920, 1080)
                .primary()
                .named("DISPLAY1"),
            DisplayInfo::new(-1280, 0, 1280, 1024).named("DISPLAY2"),
        ]);
        VirtualDesktop::from_monitors(
            geometry,
            vec![
                MonitorScale {
                    display_id: "DISPLAY1".to_string(),
                    scale: 1.0,
                },
                MonitorScale {
                    display_id: "DISPLAY2".to_string(),
                    scale: 1.25,
                },
            ],
        )
        .expect("desktop")
    }

    fn identity() -> WindowIdentity {
        WindowIdentity::new(0x100, 1000, 7)
    }

    fn observation() -> ObservationBinding {
        ObservationBinding::new("wgc", 3)
            .with_app(1000, "notepad.exe", Some(7))
            .with_window("wrt_abc", Some(4), Some(Rect::new(100, 100, 800, 600)))
            .with_display("DISPLAY1", Some(Rect::new(0, 0, 1920, 1080)), Some(1.0))
            .with_captured_at_ms(10_000)
            .with_coordinate_space_known(true)
    }

    fn click_request() -> PreflightRequest {
        let mut request = PreflightRequest::new("click");
        request.session_id = Some("session-A".to_string());
        request.observation = Some(observation());
        request.target_point = Some(Point::new(300, 300));
        request.requires_pointer_hit = true;
        request.requires_visibility = true;
        request
    }

    fn baseline() -> LiveDesktop {
        let mut live = LiveDesktop::baseline(sample_desktop());
        live.session_id = Some("session-A".to_string());
        live.now_ms = 10_000;
        live.current_observation_seq = Some(3);
        live.target_window = Some(
            LiveWindow::new(identity(), Rect::new(100, 100, 800, 600))
                .with_token("wrt_abc")
                .with_window_generation(Some(4))
                .with_app_name("notepad.exe"),
        );
        live.foreground = Some(identity());
        live.focused = Some(FocusTarget {
            window: identity(),
            token: Some("uat_focus".to_string()),
        });
        live.hit_test = Some(HitTestInfo {
            point: Point::new(300, 300),
            hit: Some(identity()),
            root: Some(identity()),
        });
        live
    }

    fn code(verdict: PreflightVerdict) -> String {
        match verdict {
            PreflightVerdict::Refuse(refusal) => refusal.code,
            PreflightVerdict::Proceed => panic!("expected refusal, got Proceed"),
        }
    }

    #[test]
    fn healthy_pointer_click_proceeds() {
        let verdict = evaluate_preflight(&click_request(), &baseline());
        assert_eq!(verdict, PreflightVerdict::Proceed);
    }

    #[test]
    fn wrong_session_and_disconnected_fail_closed() {
        let mut request = click_request();
        request.session_id = Some("session-B".to_string());
        assert_eq!(
            code(evaluate_preflight(&request, &baseline())),
            PreflightRefusalCode::WrongSession
        );
        let mut live = baseline();
        live.session_id = None;
        assert_eq!(
            code(evaluate_preflight(&click_request(), &live)),
            PreflightRefusalCode::WrongSession
        );
        let mut live = baseline();
        live.connected = false;
        assert_eq!(
            code(evaluate_preflight(&click_request(), &live)),
            PreflightRefusalCode::WrongSession
        );
    }

    #[test]
    fn secure_lock_and_unknown_desktops_refuse() {
        for desktop in [
            InputDesktopKind::secure("WinSta0\\Winlogon"),
            InputDesktopKind::Locked,
            InputDesktopKind::Unknown {
                detail: "OpenInputDesktop failed 5".to_string(),
            },
            InputDesktopKind::Interactive {
                name: "WinSta0\\Screensaver".to_string(),
            },
        ] {
            let mut live = baseline();
            live.input_desktop = desktop;
            assert_eq!(
                code(evaluate_preflight(&click_request(), &live)),
                PreflightRefusalCode::SecureDesktop
            );
        }
    }

    #[test]
    fn permission_denied_or_unknown_refuses() {
        for permission in [
            PermissionState::Denied("UIAccess denied".to_string()),
            PermissionState::Unknown,
        ] {
            let mut live = baseline();
            live.permission = permission;
            assert_eq!(
                code(evaluate_preflight(&click_request(), &live)),
                PreflightRefusalCode::PermissionUnavailable
            );
        }
    }

    #[test]
    fn unavailable_backend_or_geometry_refuses() {
        let mut live = baseline();
        live.backend_available = false;
        live.backend_detail = Some("no capture backend".to_string());
        assert_eq!(
            code(evaluate_preflight(&click_request(), &live)),
            PreflightRefusalCode::BackendUnavailable
        );
        let mut live = baseline();
        live.desktop = None;
        assert_eq!(
            code(evaluate_preflight(&click_request(), &live)),
            PreflightRefusalCode::BackendUnavailable
        );
    }

    #[test]
    fn unresolved_cleanup_or_not_ready_refuses_input() {
        for cleanup in [
            CleanupState::Pending,
            CleanupState::Failed,
            CleanupState::Unknown,
        ] {
            let mut live = baseline();
            live.cleanup = cleanup;
            assert_eq!(
                code(evaluate_preflight(&click_request(), &live)),
                PreflightRefusalCode::InputNotReady
            );
        }
        let mut live = baseline();
        live.input_ready = false;
        assert_eq!(
            code(evaluate_preflight(&click_request(), &live)),
            PreflightRefusalCode::InputNotReady
        );
    }

    #[test]
    fn stale_observation_missing_seq_age_and_identity_refuse() {
        let mut request = click_request();
        request.observation = None;
        assert_eq!(
            code(evaluate_preflight(&request, &baseline())),
            PreflightRefusalCode::StaleObservation
        );
        let mut request = click_request();
        request.observation.as_mut().expect("obs").observation_seq = 2;
        assert_eq!(
            code(evaluate_preflight(&request, &baseline())),
            PreflightRefusalCode::StaleObservation
        );
        let mut request = click_request();
        request.observation.as_mut().expect("obs").observation_seq = 0;
        assert_eq!(
            code(evaluate_preflight(&request, &baseline())),
            PreflightRefusalCode::StaleObservation
        );
        let mut live = baseline();
        live.now_ms = 10_000 + MAX_OBSERVATION_AGE_MS + 1;
        assert_eq!(
            code(evaluate_preflight(&click_request(), &live)),
            PreflightRefusalCode::StaleObservation
        );
        let mut request = click_request();
        request.observation.as_mut().expect("obs").captured_at_ms = None;
        assert_eq!(
            code(evaluate_preflight(&request, &baseline())),
            PreflightRefusalCode::StaleObservation
        );

        type BindingMutation = Box<dyn Fn(&mut ObservationBinding)>;
        let mutations: Vec<BindingMutation> = vec![
            Box::new(|obs| obs.process_generation = Some(8)),
            Box::new(|obs| obs.app_pid = Some(999)),
            Box::new(|obs| obs.window_token = Some("wrt_other".to_string())),
            Box::new(|obs| obs.window_generation = Some(5)),
            Box::new(|obs| obs.app_name = Some("other.exe".to_string())),
        ];
        for mutate in mutations {
            let mut request = click_request();
            mutate(request.observation.as_mut().expect("obs"));
            assert_eq!(
                code(evaluate_preflight(&request, &baseline())),
                PreflightRefusalCode::StaleObservation
            );
        }
        let mut live = baseline();
        live.target_window.as_mut().expect("window").window_token = None;
        assert_eq!(
            code(evaluate_preflight(&click_request(), &live)),
            PreflightRefusalCode::StaleObservation
        );
    }

    #[test]
    fn geometry_changes_and_unknown_coordinate_space_refuse() {
        let mut live = baseline();
        live.target_window.as_mut().expect("window").bounds = Rect::new(120, 100, 800, 600);
        assert_eq!(
            code(evaluate_preflight(&click_request(), &live)),
            PreflightRefusalCode::GeometryChanged
        );

        let mut request = click_request();
        request
            .observation
            .as_mut()
            .expect("obs")
            .coordinate_space_known = false;
        assert_eq!(
            code(evaluate_preflight(&request, &baseline())),
            PreflightRefusalCode::GeometryChanged
        );

        let mut request = click_request();
        let obs = request.observation.as_mut().expect("obs");
        obs.display_id = Some("DISPLAY9".to_string());
        assert_eq!(
            code(evaluate_preflight(&request, &baseline())),
            PreflightRefusalCode::GeometryChanged
        );

        let mut request = click_request();
        let obs = request.observation.as_mut().expect("obs");
        obs.display_bounds = Some(Rect::new(0, 0, 1280, 1024));
        assert_eq!(
            code(evaluate_preflight(&request, &baseline())),
            PreflightRefusalCode::GeometryChanged
        );

        let mut request = click_request();
        request.observation.as_mut().expect("obs").display_scale = Some(1.5);
        assert_eq!(
            code(evaluate_preflight(&request, &baseline())),
            PreflightRefusalCode::GeometryChanged
        );

        // Mixed DPI observation without a display scale refuses.
        let mut request = click_request();
        request.observation.as_mut().expect("obs").display_scale = None;
        assert_eq!(
            code(evaluate_preflight(&request, &baseline())),
            PreflightRefusalCode::GeometryChanged
        );

        // Point on a different-scale monitor than the observation assumed.
        let mut request = click_request();
        request.target_point = Some(Point::new(-100, 100));
        let mut live = baseline();
        live.target_window.as_mut().expect("window").bounds = Rect::new(-1280, 0, 1280, 1024);
        live.hit_test = Some(HitTestInfo {
            point: Point::new(-100, 100),
            hit: Some(identity()),
            root: Some(identity()),
        });
        assert_eq!(
            code(evaluate_preflight(&request, &live)),
            PreflightRefusalCode::GeometryChanged
        );
    }

    #[test]
    fn mixed_dpi_observation_with_matching_scale_proceeds() {
        let mut request = click_request();
        request.target_point = Some(Point::new(-300, 200));
        let obs = request.observation.as_mut().expect("obs");
        obs.display_id = Some("DISPLAY2".to_string());
        obs.display_bounds = Some(Rect::new(-1280, 0, 1280, 1024));
        obs.display_scale = Some(1.25);
        obs.window_bounds = Some(Rect::new(-1000, 100, 800, 600));
        let mut live = baseline();
        live.target_window = Some(
            LiveWindow::new(identity(), Rect::new(-1000, 100, 800, 600))
                .with_token("wrt_abc")
                .with_window_generation(Some(4))
                .with_app_name("notepad.exe"),
        );
        live.hit_test = Some(HitTestInfo {
            point: Point::new(-300, 200),
            hit: Some(identity()),
            root: Some(identity()),
        });
        assert_eq!(evaluate_preflight(&request, &live), PreflightVerdict::Proceed);
    }

    #[test]
    fn minimized_hidden_and_missing_window_refuse() {
        let mut live = baseline();
        live.target_window.as_mut().expect("window").minimized = true;
        assert_eq!(
            code(evaluate_preflight(&click_request(), &live)),
            PreflightRefusalCode::Minimized
        );
        let mut live = baseline();
        live.target_window.as_mut().expect("window").visible = false;
        assert_eq!(
            code(evaluate_preflight(&click_request(), &live)),
            PreflightRefusalCode::Minimized
        );
        let mut live = baseline();
        live.target_window = None;
        assert_eq!(
            code(evaluate_preflight(&click_request(), &live)),
            PreflightRefusalCode::TargetMissing
        );
    }

    #[test]
    fn foreground_and_keyboard_focus_checks() {
        let mut live = baseline();
        live.foreground = None;
        assert_eq!(
            code(evaluate_preflight(&click_request(), &live)),
            PreflightRefusalCode::FocusChanged
        );
        let mut live = baseline();
        live.foreground = Some(WindowIdentity::new(0x200, 2000, 1));
        assert_eq!(
            code(evaluate_preflight(&click_request(), &live)),
            PreflightRefusalCode::FocusChanged
        );

        let mut request = PreflightRequest::new("type");
        request.session_id = Some("session-A".to_string());
        request.observation = Some(observation());
        request.requires_visibility = true;
        request.target_point = None;
        assert_eq!(evaluate_preflight(&request, &baseline()), PreflightVerdict::Proceed);
        let mut live = baseline();
        live.focused = None;
        assert_eq!(code(evaluate_preflight(&request, &live)), PreflightRefusalCode::FocusChanged);
        let mut live = baseline();
        live.focused = Some(FocusTarget {
            window: WindowIdentity::new(0x200, 2000, 1),
            token: None,
        });
        assert_eq!(code(evaluate_preflight(&request, &live)), PreflightRefusalCode::FocusChanged);
    }

    #[test]
    fn occlusion_hit_test_fails_closed_and_child_root_is_accepted() {
        let mut live = baseline();
        live.hit_test = None;
        assert_eq!(
            code(evaluate_preflight(&click_request(), &live)),
            PreflightRefusalCode::Occluded
        );
        let mut live = baseline();
        live.hit_test = Some(HitTestInfo {
            point: Point::new(301, 300),
            hit: Some(identity()),
            root: Some(identity()),
        });
        assert_eq!(
            code(evaluate_preflight(&click_request(), &live)),
            PreflightRefusalCode::Occluded
        );
        let other = WindowIdentity::new(0x999, 999, 1);
        let mut live = baseline();
        live.hit_test = Some(HitTestInfo {
            point: Point::new(300, 300),
            hit: Some(other),
            root: Some(other),
        });
        assert_eq!(
            code(evaluate_preflight(&click_request(), &live)),
            PreflightRefusalCode::Occluded
        );
        // WindowFromPoint returns a child control; its root is the target.
        let child = WindowIdentity::new(0x101, 1000, 7);
        let live = LiveDesktop {
            hit_test: Some(HitTestInfo {
                point: Point::new(300, 300),
                hit: Some(child),
                root: Some(identity()),
            }),
            ..baseline()
        };
        assert_eq!(evaluate_preflight(&click_request(), &live), PreflightVerdict::Proceed);
    }

    #[test]
    fn pointer_point_must_exist_on_desktop_and_in_window() {
        let mut request = click_request();
        request.target_point = None;
        assert_eq!(
            code(evaluate_preflight(&request, &baseline())),
            PreflightRefusalCode::TargetMissing
        );
        let mut request = click_request();
        request.target_point = Some(Point::new(5000, 5000));
        assert_eq!(
            code(evaluate_preflight(&request, &baseline())),
            PreflightRefusalCode::TargetMissing
        );
        let mut request = click_request();
        request.target_point = Some(Point::new(150, 150));
        let mut live = baseline();
        live.target_window.as_mut().expect("window").bounds = Rect::new(200, 200, 800, 600);
        assert_eq!(
            code(evaluate_preflight(&request, &live)),
            PreflightRefusalCode::GeometryChanged
        );
    }

    #[test]
    fn semantic_target_checks_token_bounds_role_label_and_window() {
        let token = "uat_element".to_string();
        let mut request = PreflightRequest::new("click");
        request.session_id = Some("session-A".to_string());
        request.observation = Some(observation());
        request.target_token = Some(token.clone());
        request.target_role = Some("Button".to_string());
        request.target_label = Some("Save".to_string());
        request.target_bounds = Some(Rect::new(250, 250, 100, 50));
        request.requires_visibility = true;
        let element = LiveElement {
            token: token.clone(),
            look_id: "ulook_1".to_string(),
            worker_generation: 1,
            window: identity(),
            bounds: Rect::new(250, 250, 100, 50),
            role: "Button".to_string(),
            label: Some("Save".to_string()),
            enabled: Tri::Known(true),
            sensitive: false,
        };
        let mut live = baseline();
        live.target_element = Some(element.clone());
        // No pointer hit and a different foreground: semantic action still
        // proceeds in the background.
        live.foreground = Some(WindowIdentity::new(0x999, 999, 1));
        assert_eq!(evaluate_preflight(&request, &live), PreflightVerdict::Proceed);

        let mut live_missing = baseline();
        live_missing.target_element = None;
        assert_eq!(
            code(evaluate_preflight(&request, &live_missing)),
            PreflightRefusalCode::TargetMissing
        );
        let mut request_wrong_token = request.clone();
        request_wrong_token.target_token = Some("uat_other".to_string());
        assert_eq!(
            code(evaluate_preflight(&request_wrong_token, &live)),
            PreflightRefusalCode::TargetMissing
        );
        let mut request_wrong_role = request.clone();
        request_wrong_role.target_role = Some("Edit".to_string());
        assert_eq!(
            code(evaluate_preflight(&request_wrong_role, &live)),
            PreflightRefusalCode::TargetMissing
        );
        let mut request_wrong_label = request.clone();
        request_wrong_label.target_label = Some("Delete".to_string());
        assert_eq!(
            code(evaluate_preflight(&request_wrong_label, &live)),
            PreflightRefusalCode::TargetMissing
        );
        let element_moved = LiveElement {
            bounds: Rect::new(260, 250, 100, 50),
            ..element.clone()
        };
        let live_moved = LiveDesktop {
            target_element: Some(element_moved),
            ..live.clone()
        };
        assert_eq!(
            code(evaluate_preflight(&request, &live_moved)),
            PreflightRefusalCode::GeometryChanged
        );
        let disabled = LiveElement {
            enabled: Tri::Known(false),
            ..element.clone()
        };
        let live_disabled = LiveDesktop {
            target_element: Some(disabled),
            ..live.clone()
        };
        assert_eq!(
            code(evaluate_preflight(&request, &live_disabled)),
            PreflightRefusalCode::TargetMissing
        );
        let other_window = LiveElement {
            window: WindowIdentity::new(0x999, 999, 1),
            ..element.clone()
        };
        let live_other = LiveDesktop {
            target_element: Some(other_window),
            ..live.clone()
        };
        assert_eq!(
            code(evaluate_preflight(&request, &live_other)),
            PreflightRefusalCode::StaleObservation
        );
    }

    #[test]
    fn sensitive_request_screen_and_element_refuse() {
        let mut request = click_request();
        request.sensitive = true;
        assert_eq!(
            code(evaluate_preflight(&request, &baseline())),
            PreflightRefusalCode::TargetSensitive
        );
        let mut live = baseline();
        live.sensitive_screen = true;
        assert_eq!(
            code(evaluate_preflight(&click_request(), &live)),
            PreflightRefusalCode::TargetSensitive
        );
        let mut live = baseline();
        live.target_element = Some(LiveElement {
            token: "uat_secret".to_string(),
            look_id: "ulook_1".to_string(),
            worker_generation: 1,
            window: identity(),
            bounds: Rect::new(300, 300, 100, 30),
            role: "Edit".to_string(),
            label: Some("Password".to_string()),
            enabled: Tri::Known(true),
            sensitive: true,
        });
        assert_eq!(
            code(evaluate_preflight(&click_request(), &live)),
            PreflightRefusalCode::TargetSensitive
        );
    }

    #[test]
    fn requests_without_observation_can_still_proceed_for_non_pointer_actions() {
        let request = PreflightRequest::new("clipboard_get");
        assert_eq!(evaluate_preflight(&request, &baseline()), PreflightVerdict::Proceed);
    }

    #[test]
    fn explicit_uipi_or_integrity_denial_refuses_as_uipi_denied() {
        for detail in [
            "UIPI blocked SendInput to a higher-integrity window",
            "UIPI integrity mismatch: current rid 0x2000 cannot send to 0x3000",
            "process integrity check failed",
        ] {
            let mut live = baseline();
            live.permission = PermissionState::Denied(detail.to_string());
            let verdict = evaluate_preflight(&click_request(), &live);
            let refusal = verdict.refusal().expect("UIPI denial must refuse");
            assert_eq!(
                refusal.code,
                PreflightRefusalCode::UipiDenied,
                "detail {detail:?} should be classified as UIPI"
            );
            assert!(
                refusal.detail.to_ascii_lowercase().contains("uipi")
                    || refusal.detail.to_ascii_lowercase().contains("integrity"),
                "refusal keeps the platform detail: {}",
                refusal.detail
            );
            assert!(
                refusal.recovery.to_lowercase().contains("elevated")
                    || !refusal.recovery.is_empty()
            );
        }

        // A generic accessibility/permission denial keeps its own code and
        // must not be mislabeled as a UIPI integrity mismatch.
        let mut live = baseline();
        live.permission = PermissionState::Denied("accessibility access revoked".to_string());
        assert_eq!(
            code(evaluate_preflight(&click_request(), &live)),
            PreflightRefusalCode::PermissionUnavailable
        );
    }

    #[test]
    fn pid_reuse_on_same_hwnd_and_window_replacement_refuse() {
        // Same HWND, new PID: the old process exited and Windows reused the
        // window handle for a different process.
        let mut live = baseline();
        live.target_window.as_mut().expect("window").identity = WindowIdentity::new(0x100, 1001, 7);
        let verdict = evaluate_preflight(&click_request(), &live);
        let refusal = verdict.refusal().expect("PID mismatch must refuse");
        assert_eq!(refusal.code, PreflightRefusalCode::StaleObservation);
        assert!(refusal.detail.contains("observed PID 1000"), "{}", refusal.detail);
        assert!(refusal.detail.contains("PID 1001"), "{}", refusal.detail);

        // PID reused on the very same HWND with a new process generation:
        // the PID and HWND look unchanged but the process is not the same.
        let mut request = click_request();
        request
            .observation
            .as_mut()
            .expect("obs")
            .process_generation = Some(6);
        let mut live = baseline();
        live.target_window.as_mut().expect("window").identity = identity();
        let verdict = evaluate_preflight(&request, &live);
        let refusal = verdict.refusal().expect("PID reuse must refuse");
        assert_eq!(refusal.code, PreflightRefusalCode::StaleObservation);
        assert!(
            refusal.detail.contains("process generation 6"),
            "detail names the observed generation: {}",
            refusal.detail
        );
        assert!(
            refusal.detail.contains("current is 7"),
            "detail names the live generation: {}",
            refusal.detail
        );

        // Same HWND, PID and app name but the window object was replaced:
        // its generation and opaque token changed.
        let mut live = baseline();
        live.target_window = Some(
            LiveWindow::new(identity(), Rect::new(100, 100, 800, 600))
                .with_token("wrt_new")
                .with_window_generation(Some(5))
                .with_app_name("notepad.exe"),
        );
        let verdict = evaluate_preflight(&click_request(), &live);
        let refusal = verdict.refusal().expect("window replacement must refuse");
        assert_eq!(refusal.code, PreflightRefusalCode::StaleObservation);
        assert!(
            refusal.detail.contains("window generation 4"),
            "detail names the observed window generation: {}",
            refusal.detail
        );
        assert!(
            refusal.detail.contains("current is 5"),
            "detail names the current window generation: {}",
            refusal.detail
        );

        // A mismatch that passes generation but not token also refuses.
        let mut live = baseline();
        live.target_window = Some(
            LiveWindow::new(identity(), Rect::new(100, 100, 800, 600))
                .with_token("wrt_other")
                .with_window_generation(Some(4))
                .with_app_name("notepad.exe"),
        );
        let verdict = evaluate_preflight(&click_request(), &live);
        let refusal = verdict.refusal().expect("token mismatch must refuse");
        assert_eq!(refusal.code, PreflightRefusalCode::StaleObservation);
        assert!(refusal.detail.contains("wrt_abc"), "{}", refusal.detail);
        assert!(refusal.detail.contains("wrt_other"), "{}", refusal.detail);
    }
}
