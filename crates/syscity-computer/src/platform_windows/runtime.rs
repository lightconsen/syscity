//! Native runtime composing capture, native input, UIA and preflight on one
//! observation timeline.
//!
//! The composition is host-independent: [`DesktopProbe`] supplies live facts,
//! and the individual services are injected as traits. On Windows the probe
//! calls the Win32 layer and the services use `SendInput` and the COM UIA
//! worker. Fakes drive the same runtime in unit tests on every host.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crate::display::DisplayGeometry;
use crate::element_index::{ActionTarget, SnapshotCache};
use crate::platform_windows::capture::{
    now_unix_ms, CaptureError, CaptureMetadata, CaptureProvider, CaptureRequest, CaptureResult,
    CaptureService, VirtualDesktop,
};
use crate::platform_windows::env::WindowsNativeSwitches;
use crate::platform_windows::input::{
    InputBackend, InputBatch, InputDisposition, InputError, InputOutcome, InputOwner, InputService,
};
use crate::platform_windows::preflight::{
    evaluate_preflight, FocusTarget, HitTestInfo, InputDesktopKind, LiveDesktop, LiveElement,
    LiveWindow, ObservationBinding as NativeObservation, PermissionState,
    PreflightRequest as NativePreflightRequest,
};
use crate::platform_windows::root::{
    RootRegistry, RootTokenFactory, WindowDescriptor, WindowIdentity, WindowObservation,
};
use crate::platform_windows::uia::{
    LookElement, LookTarget, ScrollAmount as UiaScrollAmount,
    ScrollDirection as UiaScrollDirection, TreeLimits, UiaAction, UiaBackend, UiaEngine, UiaError,
    UiaOutcome, UiaPatternKind, UiaReadback,
};
use crate::platform_windows::uia_worker::WorkerClient;
use crate::types::{
    AcceptedInputPrefix, ActionEffect, ActionEvidence, ActionResult, AxAction, CleanupState,
    DeliveryDisposition, HitTestResult, ObservationBinding, Occluder, Point, PreflightRefusal,
    PreflightRefusalCode, PreflightRequest, PreflightVerdict, Rect, Rung, UiElement,
};
use crate::{ComputerError, Result};

/// Live display/backend readiness at one instant.
#[derive(Debug, Clone, PartialEq)]
pub struct ProbeDesktop {
    pub desktop: Option<VirtualDesktop>,
    pub ready: bool,
    pub detail: Option<String>,
}

/// Live window facts from the OS probe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeWindow {
    pub identity: WindowIdentity,
    pub title: String,
    pub bounds: Rect,
    pub visible: bool,
    pub minimized: bool,
    pub maximized: bool,
    pub foreground: bool,
    pub focused: bool,
    pub app_name: Option<String>,
    pub exe_path: Option<String>,
}

impl ProbeWindow {
    /// Human/app identity used in observation bindings and app matching.
    pub fn display_name(&self) -> String {
        if let Some(name) = self.app_name.as_deref().filter(|n| !n.is_empty()) {
            return name.to_string();
        }
        if let Some(path) = self.exe_path.as_deref().filter(|p| !p.is_empty()) {
            let file = path.rsplit(['/', '\\']).next().unwrap_or(path);
            if !file.is_empty() {
                return file.to_string();
            }
        }
        self.title.clone()
    }

    fn observation(&self, desktop: Option<&VirtualDesktop>) -> WindowObservation {
        let display_id = desktop.and_then(|desktop| {
            let center = Point::new(
                self.bounds.x.saturating_add(self.bounds.width as i32 / 2),
                self.bounds.y.saturating_add(self.bounds.height as i32 / 2),
            );
            desktop
                .display_at(center)
                .map(|(index, _)| desktop.display_id(index))
        });
        WindowObservation {
            identity: self.identity,
            title: self.title.clone(),
            bounds: self.bounds,
            visible: self.visible,
            minimized: self.minimized,
            maximized: self.maximized,
            foreground: self.foreground,
            focused: self.focused,
            display_id,
        }
    }
}

/// OS boundary supplying live desktop facts to the runtime.
pub trait DesktopProbe: Send + Sync {
    fn desktop(&self) -> ProbeDesktop;
    fn window(&self, hwnd: u64) -> Option<ProbeWindow>;
    fn windows(&self, limit: usize) -> Vec<ProbeWindow>;
    fn foreground(&self) -> Option<ProbeWindow>;
    fn input_desktop(&self) -> InputDesktopKind;
    fn permission(&self, target_pid: Option<u32>) -> PermissionState;
    fn hit_test(&self, point: Point) -> Option<HitTestInfo>;
    fn connected(&self) -> bool {
        true
    }
}

/// Result of resolving an observation helper against a display layout.
fn display_for_bounds(desktop: &VirtualDesktop, bounds: &Rect) -> Option<(usize, String)> {
    let matching: Vec<usize> = desktop
        .geometry
        .displays
        .iter()
        .enumerate()
        .filter(|(_, display)| {
            let r = display.rect();
            r.x <= bounds.x
                && r.y <= bounds.y
                && r.x.saturating_add(r.width as i32)
                    >= bounds.x.saturating_add(bounds.width as i32)
                && r.y.saturating_add(r.height as i32)
                    >= bounds.y.saturating_add(bounds.height as i32)
        })
        .map(|(index, _)| index)
        .collect();
    if matching.len() == 1 {
        let index = matching[0];
        return Some((index, desktop.display_id(index)));
    }
    None
}

fn display_index_by_id(desktop: &VirtualDesktop, id: &str) -> Option<usize> {
    desktop
        .geometry
        .displays
        .iter()
        .enumerate()
        .find(|(index, _)| desktop.display_id(*index) == id)
        .map(|(index, _)| index)
}

/// Map a public semantic action onto a supported UIA pattern operation.
fn map_uia_action(
    token: &str,
    action: &AxAction,
    supports: impl Fn(UiaPatternKind) -> bool,
    read_expanded: impl FnOnce() -> std::result::Result<bool, UiaError>,
) -> std::result::Result<UiaAction, UiaError> {
    let unsupported = |pattern: UiaPatternKind| UiaError::PatternUnsupported {
        pattern,
        element: token.to_string(),
    };
    match action {
        AxAction::Press => {
            if supports(UiaPatternKind::Invoke) {
                Ok(UiaAction::Invoke)
            } else if supports(UiaPatternKind::Toggle) {
                Ok(UiaAction::Toggle)
            } else if supports(UiaPatternKind::SelectionItem) {
                Ok(UiaAction::Select)
            } else if supports(UiaPatternKind::ExpandCollapse) {
                if read_expanded()? {
                    Ok(UiaAction::Collapse)
                } else {
                    Ok(UiaAction::Expand)
                }
            } else {
                Err(unsupported(UiaPatternKind::Invoke))
            }
        }
        AxAction::Invoke => {
            if supports(UiaPatternKind::Invoke) {
                Ok(UiaAction::Invoke)
            } else {
                Err(unsupported(UiaPatternKind::Invoke))
            }
        }
        AxAction::Toggle => {
            if supports(UiaPatternKind::Toggle) {
                Ok(UiaAction::Toggle)
            } else {
                Err(unsupported(UiaPatternKind::Toggle))
            }
        }
        AxAction::Select => {
            if supports(UiaPatternKind::SelectionItem) {
                Ok(UiaAction::Select)
            } else {
                Err(unsupported(UiaPatternKind::SelectionItem))
            }
        }
        AxAction::AddToSelection => {
            if supports(UiaPatternKind::SelectionItem) {
                Ok(UiaAction::AddToSelection)
            } else {
                Err(unsupported(UiaPatternKind::SelectionItem))
            }
        }
        AxAction::RemoveFromSelection => {
            if supports(UiaPatternKind::SelectionItem) {
                Ok(UiaAction::RemoveFromSelection)
            } else {
                Err(unsupported(UiaPatternKind::SelectionItem))
            }
        }
        AxAction::Expand => {
            if supports(UiaPatternKind::ExpandCollapse) {
                Ok(UiaAction::Expand)
            } else {
                Err(unsupported(UiaPatternKind::ExpandCollapse))
            }
        }
        AxAction::Collapse => {
            if supports(UiaPatternKind::ExpandCollapse) {
                Ok(UiaAction::Collapse)
            } else {
                Err(unsupported(UiaPatternKind::ExpandCollapse))
            }
        }
        AxAction::SetValue { value } => {
            if supports(UiaPatternKind::Value) {
                Ok(UiaAction::SetValue { value: value.clone() })
            } else if supports(UiaPatternKind::RangeValue) {
                let parsed = value.trim().parse::<f64>().ok().filter(|v| v.is_finite());
                match parsed {
                    Some(value) => Ok(UiaAction::SetRangeValue { value }),
                    None => Err(unsupported(UiaPatternKind::RangeValue)),
                }
            } else {
                Err(unsupported(UiaPatternKind::Value))
            }
        }
        AxAction::Scroll { direction } => {
            if supports(UiaPatternKind::Scroll) {
                let direction = match direction {
                    crate::types::ScrollDirection::Up => UiaScrollDirection::Up,
                    crate::types::ScrollDirection::Down => UiaScrollDirection::Down,
                    crate::types::ScrollDirection::Left => UiaScrollDirection::Left,
                    crate::types::ScrollDirection::Right => UiaScrollDirection::Right,
                };
                Ok(UiaAction::Scroll {
                    direction,
                    amount: UiaScrollAmount::LargeIncrement,
                    steps: 1,
                })
            } else {
                Err(unsupported(UiaPatternKind::Scroll))
            }
        }
        AxAction::Increment => {
            if supports(UiaPatternKind::RangeValue) {
                Ok(UiaAction::Increment)
            } else {
                Err(unsupported(UiaPatternKind::RangeValue))
            }
        }
        AxAction::Decrement => {
            if supports(UiaPatternKind::RangeValue) {
                Ok(UiaAction::Decrement)
            } else {
                Err(unsupported(UiaPatternKind::RangeValue))
            }
        }
        AxAction::ShowMenu => Err(UiaError::UnsupportedAction {
            action: "show_menu".to_string(),
            reason: "Windows UI Automation exposes no standard ShowMenu pattern".to_string(),
        }),
        AxAction::Focus => Ok(UiaAction::Focus),
    }
}

/// Compose native capture, input, UIA and preflight over one probe.
pub struct NativeRuntime {
    switches: WindowsNativeSwitches,
    probe: Arc<dyn DesktopProbe>,
    capture: CaptureService,
    input: InputService,
    uia: UiaEngine,
    worker: Option<Arc<WorkerClient>>,
    roots: Mutex<RootRegistry>,
    observation_seq: AtomicU64,
    last_binding: Mutex<Option<ObservationBinding>>,
    session_id: Mutex<Option<String>>,
}

impl NativeRuntime {
    /// Build the runtime from injected boundaries.
    pub fn new(
        switches: WindowsNativeSwitches,
        probe: Arc<dyn DesktopProbe>,
        providers: Vec<Arc<dyn CaptureProvider>>,
        initial_desktop: VirtualDesktop,
        input_backend: Arc<dyn InputBackend>,
        uia_backend: Arc<dyn UiaBackend>,
        worker: Option<Arc<WorkerClient>>,
    ) -> Self {
        Self {
            switches,
            probe,
            capture: CaptureService::new(providers, initial_desktop),
            input: InputService::new(input_backend),
            uia: UiaEngine::new(uia_backend),
            worker,
            roots: Mutex::new(RootRegistry::new(RootTokenFactory::new(format!(
                "syscity-windows-roots-{}",
                uuid::Uuid::new_v4()
            )))),
            observation_seq: AtomicU64::new(0),
            last_binding: Mutex::new(None),
            session_id: Mutex::new(None),
        }
    }

    pub fn switches(&self) -> &WindowsNativeSwitches {
        &self.switches
    }

    /// Current observation sequence; every capture, tree read, input dispatch
    /// and cleanup advances it so stale bindings are visible.
    pub fn observation_seq(&self) -> u64 {
        self.observation_seq.load(Ordering::SeqCst)
    }

    /// Most recent observation binding, when an observation succeeded.
    pub fn observation_binding(&self) -> Option<ObservationBinding> {
        self.last_binding
            .lock()
            .ok()
            .and_then(|guard| guard.clone())
    }

    /// Bind this runtime to a session; the first session wins.
    pub fn bind_session(&self, session_id: Option<&str>) {
        let Some(session) = session_id.filter(|s| !s.is_empty()) else {
            return;
        };
        if let Ok(mut guard) = self.session_id.lock() {
            if guard.is_none() {
                *guard = Some(session.to_string());
            }
        }
    }

    pub fn current_session(&self) -> Option<String> {
        self.session_id.lock().ok().and_then(|g| g.clone())
    }

    fn owner(&self) -> InputOwner {
        InputOwner::new(self.current_session(), None, None)
    }

    /// Advance the observation epoch and clear the binding so a plan made
    /// against the previous screen cannot be replayed against this one.
    fn invalidate_observation(&self) {
        self.observation_seq.fetch_add(1, Ordering::SeqCst);
        if let Ok(mut guard) = self.last_binding.lock() {
            *guard = None;
        }
        self.capture.invalidate();
    }

    pub fn input_ready(&self) -> bool {
        self.input.input_ready() && self.input.is_owner_ready(&self.owner())
    }

    pub fn cleanup_state(&self) -> CleanupState {
        self.input.cleanup_state()
    }

    /// The ready physical virtual desktop used by native input and geometry
    /// conversion. Fails closed when geometry or DPI readiness is unknown.
    pub fn current_desktop(&self) -> std::result::Result<VirtualDesktop, CaptureError> {
        let probe = self.probe.desktop();
        let Some(desktop) = probe.desktop else {
            return Err(CaptureError::GeometryUnknown);
        };
        if !probe.ready {
            return Err(CaptureError::BackendUnavailable(probe.detail.unwrap_or_else(|| {
                "physical virtual desktop geometry or DPI readiness is unavailable".to_string()
            })));
        }
        self.capture.update_desktop(desktop.clone());
        Ok(desktop)
    }

    pub fn display_geometry(&self) -> std::result::Result<DisplayGeometry, CaptureError> {
        self.current_desktop().map(|desktop| desktop.geometry)
    }

    /// The application owning the foreground window, when established.
    pub fn foreground_app(&self) -> Option<String> {
        self.probe
            .foreground()
            .map(|window| window.display_name())
            .filter(|name| !name.is_empty())
    }

    /// The application owning the window the OS reports at `point`.
    pub fn application_at(&self, point: Point) -> Option<String> {
        self.application_identity_at(point)
            .and_then(|identity| identity.app)
    }

    fn identity_for_window(window: &ProbeWindow) -> crate::app_scope::AppTargetIdentity {
        crate::app_scope::AppTargetIdentity::new(Some(window.display_name()))
            .with_pid(Some(window.identity.pid))
            .with_exe_path(window.exe_path.clone())
            .with_hwnd(Some(window.identity.hwnd))
    }

    /// Live identity of the foreground window: name, PID, executable, HWND.
    pub fn foreground_identity(&self) -> Option<crate::app_scope::AppTargetIdentity> {
        self.probe
            .foreground()
            .map(|window| Self::identity_for_window(&window))
    }

    /// Live identity of the window the OS reports at `point`.
    pub fn application_identity_at(
        &self,
        point: Point,
    ) -> Option<crate::app_scope::AppTargetIdentity> {
        let info = self.probe.hit_test(point)?;
        let identity = info.root.or(info.hit)?;
        let window = self.probe.window(identity.hwnd).or_else(|| {
            self.probe
                .windows(1024)
                .into_iter()
                .find(|w| w.identity.is_same_lifetime(&identity))
        })?;
        Some(Self::identity_for_window(&window))
    }

    /// Identity of the exact window a target element belongs to, when the
    /// opaque token still resolves in the native look store.
    pub fn target_identity(
        &self,
        target: Option<&ActionTarget>,
    ) -> Option<crate::app_scope::AppTargetIdentity> {
        let token = target?.element.as_ref()?.id.as_str();
        let binding = self.uia.token_binding(token).ok().flatten()?;
        let element = self
            .uia
            .resolve_bound(token, Some(&binding.look_id), Some(binding.generation))
            .ok()?;
        let window = self
            .probe
            .window(element.target.identity.hwnd)
            .or_else(|| {
                self.probe
                    .windows(1024)
                    .into_iter()
                    .find(|w| w.identity.is_same_lifetime(&element.target.identity))
            })?;
        Some(Self::identity_for_window(&window))
    }

    /// Whether the target element is marked password/protected by UIA.
    ///
    /// A token that no longer resolves returns false here; UIA dispatch then
    /// refuses it as stale/protected on its own.
    pub fn target_is_protected(&self, target: Option<&ActionTarget>) -> bool {
        let Some(token) = target
            .and_then(|target| target.element.as_ref())
            .map(|e| e.id.as_str())
        else {
            return false;
        };
        let Ok(Some(binding)) = self.uia.token_binding(token) else {
            return false;
        };
        self.uia
            .resolve_bound(token, Some(&binding.look_id), Some(binding.generation))
            .map(|element| element.node.is_sensitive())
            .unwrap_or(false)
    }

    /// Hit-test `point` against a semantic element's observed window.
    pub fn hit_test_result(&self, point: Point, target: Option<&ActionTarget>) -> HitTestResult {
        let Some(info) = self.probe.hit_test(point) else {
            return HitTestResult::Unknown;
        };
        let Some(root) = info.root.or(info.hit) else {
            return HitTestResult::Unknown;
        };
        let Some(element) = target.and_then(|target| target.element.as_ref()) else {
            return HitTestResult::Unknown;
        };
        let Ok(live) = self.resolve_live_element(&element.id) else {
            return HitTestResult::Unknown;
        };
        if root.is_same_lifetime(&live.window) {
            return HitTestResult::ReachesTarget;
        }
        let window = self.probe.window(root.hwnd).or_else(|| {
            self.probe
                .windows(1024)
                .into_iter()
                .find(|w| w.identity.is_same_lifetime(&root))
        });
        let role = window
            .as_ref()
            .map(|w| w.display_name())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| "window".to_string());
        let label = window
            .as_ref()
            .map(|w| w.title.clone())
            .filter(|title| !title.is_empty());
        let mut occluder = Occluder::new(role, label);
        if let Some(bounds) = window.map(|w| w.bounds) {
            occluder = occluder.with_bounds(bounds);
        }
        HitTestResult::InterceptedBy(occluder)
    }

    pub fn backend_available(&self, semantic: bool) -> (bool, Option<String>) {
        if semantic {
            if !self.switches.native_uia {
                return (false, Some("native Windows UIA is disabled".to_string()));
            }
            (true, None)
        } else if !self.switches.native_input {
            (false, Some("native Windows input is disabled".to_string()))
        } else {
            (true, None)
        }
    }

    fn refresh_windows(&self) -> (Option<VirtualDesktop>, Vec<ProbeWindow>) {
        let desktop_probe = self.probe.desktop();
        let desktop = desktop_probe.desktop;
        if let Some(desktop) = desktop.as_ref() {
            self.capture.update_desktop(desktop.clone());
        }
        let windows = self.probe.windows(1024);
        let observations: Vec<WindowObservation> = windows
            .iter()
            .map(|window| window.observation(desktop.as_ref()))
            .collect();
        let identities: Vec<WindowIdentity> = windows.iter().map(|w| w.identity).collect();
        if let Ok(mut roots) = self.roots.lock() {
            roots.retain_identities(&identities);
            for observation in observations {
                roots.observe(observation);
            }
        }
        (desktop, windows)
    }

    fn observe_one(
        &self,
        window: &ProbeWindow,
        desktop: Option<&VirtualDesktop>,
    ) -> Option<WindowDescriptor> {
        let mut roots = self.roots.lock().ok()?;
        Some(roots.observe(window.observation(desktop)))
    }

    fn descriptor_for_window(
        &self,
        window: &ProbeWindow,
        desktop: Option<&VirtualDesktop>,
    ) -> Option<WindowDescriptor> {
        self.observe_one(window, desktop)
    }

    /// Resolve an app query against the live top-level windows.
    fn select_window<'a>(
        &self,
        windows: &'a [ProbeWindow],
        app: Option<&str>,
    ) -> Result<&'a ProbeWindow> {
        if let Some(app) = app.map(str::trim).filter(|a| !a.is_empty()) {
            let needle = app.to_ascii_lowercase();
            let matches: Vec<&ProbeWindow> = windows
                .iter()
                .filter(|window| {
                    let display = window.display_name().to_ascii_lowercase();
                    let exe = window
                        .exe_path
                        .as_deref()
                        .map(|p| {
                            p.rsplit(['/', '\\'])
                                .next()
                                .unwrap_or(p)
                                .to_ascii_lowercase()
                        })
                        .unwrap_or_default();
                    let stem = exe.strip_suffix(".exe").unwrap_or(&exe).to_string();
                    display == needle
                        || exe == needle
                        || (!stem.is_empty() && stem == needle)
                        || window.title.to_ascii_lowercase().contains(&needle)
                })
                .collect();
            if matches.is_empty() {
                return Err(ComputerError::ElementNotFound(format!(
                    "no live top-level window matches application {app:?}"
                )));
            }
            if matches.len() == 1 {
                return Ok(matches[0]);
            }
            if let Some(foreground) = matches.iter().find(|w| w.foreground) {
                return Ok(foreground);
            }
            if let Some(focused) = matches.iter().find(|w| w.focused) {
                return Ok(focused);
            }
            return Err(ComputerError::ToolFailed(format!(
                "application {app:?} matches {} live windows; refine the app name",
                matches.len()
            )));
        }
        if let Some(foreground) = windows.iter().find(|w| w.foreground) {
            return Ok(foreground);
        }
        if let Some(visible) = windows.iter().find(|w| w.visible && !w.minimized) {
            return Ok(visible);
        }
        Err(ComputerError::ElementNotFound(
            "no live top-level window is available to read".to_string(),
        ))
    }

    /// Native capture with region crop, cursor option, fresh-cache bypass and
    /// diagnostics metadata. Advances the observation timeline on success.
    pub fn capture(
        &self,
        region: Option<Rect>,
        include_cursor: bool,
        fresh: bool,
    ) -> std::result::Result<CaptureResult, CaptureError> {
        let desktop = self.prepare_capture_desktop()?;
        self.capture_for_desktop(&desktop, region, None, include_cursor, fresh)
    }

    /// Native capture of one live top-level window's screen rectangle.
    ///
    /// The rectangle is read from the screen compositor path used by
    /// [`Self::capture`], so occluded pixels remain occluded rather than being
    /// replaced by a `PrintWindow` substitute. Minimized or hidden windows fail
    /// closed and require an explicit restore and re-observation.
    pub fn capture_window(
        &self,
        window_query: &str,
        include_cursor: bool,
        fresh: bool,
    ) -> std::result::Result<CaptureResult, CaptureError> {
        let desktop = self.prepare_capture_desktop()?;
        let windows = self.probe.windows(1024);
        let window = self
            .select_window(&windows, Some(window_query))
            .map_err(|error| CaptureError::TargetNotFound(error.to_string()))?;
        if window.minimized || !window.visible {
            return Err(CaptureError::TargetNotFound(format!(
                "window {} is minimized or hidden; restore and re-observe explicitly",
                window.title
            )));
        }
        let descriptor = self.observe_one(window, Some(&desktop)).ok_or_else(|| {
            CaptureError::BackendUnavailable(
                "window root registry is unavailable for native capture".to_string(),
            )
        })?;
        let label = window.display_name();
        self.capture_for_desktop(
            &desktop,
            Some(descriptor.bounds),
            Some((&descriptor, label)),
            include_cursor,
            fresh,
        )
    }

    /// Native UIA backend label for tool diagnostics.
    pub fn uia_backend_name(&self) -> &'static str {
        self.uia.backend_name()
    }

    /// Current native UIA look-store generation for tool diagnostics.
    pub fn uia_generation(&self) -> u64 {
        self.uia.generation().unwrap_or_default()
    }

    fn prepare_capture_desktop(&self) -> std::result::Result<VirtualDesktop, CaptureError> {
        if !self.switches.native_capture {
            return Err(CaptureError::BackendUnavailable(
                "native Windows capture is disabled by SYSCITY_WINDOWS_NATIVE_CAPTURE=0"
                    .to_string(),
            ));
        }
        let desktop_probe = self.probe.desktop();
        let Some(desktop) = desktop_probe.desktop else {
            return Err(CaptureError::GeometryUnknown);
        };
        if !desktop_probe.ready {
            return Err(CaptureError::BackendUnavailable(desktop_probe.detail.unwrap_or_else(
                || "physical virtual desktop geometry or DPI readiness is unavailable".to_string(),
            )));
        }
        self.capture.update_desktop(desktop.clone());
        Ok(desktop)
    }

    fn capture_for_desktop(
        &self,
        desktop: &VirtualDesktop,
        region: Option<Rect>,
        window: Option<(&WindowDescriptor, String)>,
        include_cursor: bool,
        fresh: bool,
    ) -> std::result::Result<CaptureResult, CaptureError> {
        if let Some(region) = region {
            if region.width == 0 || region.height == 0 {
                return Err(CaptureError::InvalidDimensions);
            }
        }
        let mut request = match region {
            Some(region) => CaptureRequest::region(region),
            None => CaptureRequest::full(),
        };
        request.include_cursor = include_cursor;
        request.fresh = fresh;
        if let Some((descriptor, _)) = window {
            request.window_token = Some(descriptor.window_token());
        }
        let result = self
            .capture
            .capture(&request, self.switches.capture_backend)?;
        let binding = self
            .capture_binding(&result.metadata, desktop)
            .map(|binding| {
                if let Some((descriptor, label)) = &window {
                    let token = descriptor.window_token();
                    let mut binding = binding.with_window(
                        token.clone(),
                        Some(descriptor.bounds),
                        Some(label.clone()),
                        Some(descriptor.identity.pid as i32),
                        Some(descriptor.identity.process_generation),
                    );
                    binding.window_hwnd_token = Some(token);
                    binding.window_generation = Some(descriptor.generation);
                    binding
                } else {
                    binding
                }
            });
        if let Some(binding) = binding {
            let seq = self.observation_seq.fetch_add(1, Ordering::SeqCst) + 1;
            let binding = ObservationBinding {
                observation_seq: seq,
                ..binding
            };
            if let Ok(mut guard) = self.last_binding.lock() {
                *guard = Some(binding);
            }
        } else {
            self.invalidate_observation();
        }
        Ok(result)
    }

    fn capture_binding(
        &self,
        metadata: &CaptureMetadata,
        desktop: &VirtualDesktop,
    ) -> Option<ObservationBinding> {
        let mut binding = ObservationBinding::new(metadata.backend.as_str());
        binding.captured_at_ms = metadata.captured_at_ms;
        binding.coordinate_space_known = metadata.coordinate_space_known;
        let display = if let Some(id) = metadata.display_id.as_deref() {
            display_index_by_id(desktop, id).map(|index| (index, id.to_string()))
        } else {
            display_for_bounds(desktop, &metadata.region)
        };
        if let Some((index, id)) = display {
            let display = &desktop.geometry.displays[index];
            let scale = metadata
                .display_scale
                .or_else(|| desktop.scale_for_display(index))
                .map(f64::from)
                .unwrap_or(1.0);
            binding = binding.with_display(id, display.rect(), scale);
        }
        Some(binding)
    }

    /// Native UIA tree read scoped to one exact top-level window identity.
    /// Tokens are minted by the native look store and preserved in the
    /// snapshot cache.
    pub async fn read_tree(
        &self,
        app: Option<&str>,
        snapshots: &SnapshotCache,
    ) -> Result<Vec<UiElement>> {
        self.read_tree_limited(app, snapshots, TreeLimits::default())
            .await
    }

    /// [`Self::read_tree`] with explicit traversal limits, clamped by the
    /// native UIA worker's hard caps.
    pub async fn read_tree_limited(
        &self,
        app: Option<&str>,
        snapshots: &SnapshotCache,
        limits: TreeLimits,
    ) -> Result<Vec<UiElement>> {
        if !self.switches.native_uia {
            return Err(ComputerError::ToolFailed(
                "native Windows UIA is disabled by SYSCITY_WINDOWS_NATIVE_UIA=0".to_string(),
            ));
        }
        let (desktop, windows) = self.refresh_windows();
        let Some(desktop) = desktop else {
            return Err(ComputerError::ToolFailed(
                "physical display geometry is unavailable; refusing native UIA tree".to_string(),
            ));
        };
        let window = self.select_window(&windows, app)?;
        if window.minimized || !window.visible {
            return Err(ComputerError::ToolFailed(format!(
                "target window {} is minimized or hidden; restore and re-observe explicitly",
                window.title
            )));
        }
        let descriptor = self
            .descriptor_for_window(window, Some(&desktop))
            .ok_or_else(|| {
                ComputerError::ToolFailed(
                    "window root registry is unavailable for native UIA".to_string(),
                )
            })?;
        let app_label = window.display_name();
        let target = LookTarget::new(window.identity)
            .with_window_token(descriptor.window_token())
            .with_app_name(app_label.clone());
        let read = match self.uia.read_tree(&target, limits.clamped()) {
            Ok(read) => read,
            Err(error) => {
                self.recover_uia_error(&error);
                return Err(ComputerError::ToolFailed(format!(
                    "native UIA tree read failed: {error}"
                )));
            }
        };
        let backend = format!("uia:{}", self.uia.backend_name());
        let roots = read.roots.clone();
        let stored = snapshots.store(roots, Some(app_label.clone())).await;
        let token = descriptor.window_token();
        let mut binding = ObservationBinding::new(backend);
        binding.snapshot_id = Some(stored.id);
        binding.captured_at_ms = now_unix_ms();
        binding.coordinate_space_known = true;
        let mut binding = binding.with_window(
            token.clone(),
            Some(descriptor.bounds),
            Some(app_label),
            Some(window.identity.pid as i32),
            Some(window.identity.process_generation),
        );
        binding.window_hwnd_token = Some(token);
        binding.window_generation = Some(descriptor.generation);
        if let Some((index, id)) = display_for_bounds(&desktop, &descriptor.bounds) {
            let display = &desktop.geometry.displays[index];
            binding = binding.with_display(
                id,
                display.rect(),
                desktop
                    .scale_for_display(index)
                    .map(f64::from)
                    .unwrap_or(1.0),
            );
        }
        let seq = self.observation_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let binding = ObservationBinding {
            observation_seq: seq,
            ..binding
        };
        if let Ok(mut guard) = self.last_binding.lock() {
            *guard = Some(binding);
        }
        self.capture.invalidate();
        Ok(stored.roots)
    }

    /// Preflight one planned action against live desktop/window facts.
    pub fn preflight(&self, request: &PreflightRequest) -> PreflightVerdict {
        if !self.switches.native_preflight {
            return PreflightVerdict::Proceed;
        }
        let mut request = NativePreflightRequest::from_canonical(request);
        if request.observation.is_none() {
            request.observation = self
                .observation_binding()
                .map(|binding| NativeObservation::from_canonical(&binding));
        }
        if let Some(session) = request.session_id.as_deref() {
            self.bind_session(Some(session));
        }
        let probe = self.probe.desktop();
        let desktop = probe.desktop.clone();
        if let Some(desktop) = desktop.as_ref() {
            self.capture.update_desktop(desktop.clone());
        }
        let windows = self.probe.windows(1024);

        let point = request.target_point;
        let hit = point.and_then(|point| self.probe.hit_test(point));

        // Semantic target validation from the immutable look store.
        let mut target_element: Option<LiveElement> = None;
        let mut element_window: Option<WindowIdentity> = None;
        if let Some(token) = request.target_token.as_deref() {
            if let Ok(element) = self.resolve_live_element(token) {
                element_window = Some(element.window);
                target_element = Some(element);
            }
        }

        // Which window does the request target?
        let observation = request.observation.as_ref();
        let mut target_identity = element_window;
        if target_identity.is_none() {
            if let Some(token) = observation.and_then(|obs| obs.window_token.as_deref()) {
                target_identity = self
                    .roots
                    .lock()
                    .ok()
                    .and_then(|roots| roots.get(token).map(|d| d.identity));
            }
        }
        if target_identity.is_none() && request.requires_pointer_hit {
            if let Some(hit) = hit.as_ref() {
                target_identity = hit.root.or(hit.hit);
            }
        }
        if target_identity.is_none() && (request.action == "type" || request.action == "key_press")
        {
            target_identity = self.probe.foreground().map(|w| w.identity);
        }
        if target_identity.is_none() {
            if let Some(pid) = observation.and_then(|obs| obs.app_pid) {
                let matching: Vec<&ProbeWindow> =
                    windows.iter().filter(|w| w.identity.pid == pid).collect();
                if matching.len() == 1 {
                    target_identity = Some(matching[0].identity);
                }
            }
        }

        // Observe the target window so its current token/generation exists.
        let probe_window = target_identity.and_then(|identity| {
            windows
                .iter()
                .find(|w| w.identity.is_same_lifetime(&identity))
                .cloned()
                .or_else(|| self.probe.window(identity.hwnd))
        });
        let target_window = probe_window.as_ref().and_then(|window| {
            let descriptor = self.descriptor_for_window(window, desktop.as_ref())?;
            let app_name = window.display_name();
            Some(
                LiveWindow::new(window.identity, window.bounds)
                    .with_token(descriptor.window_token())
                    .with_window_generation(Some(descriptor.generation))
                    .with_app_name(app_name),
            )
        });
        let foreground_window = self.probe.foreground();
        let foreground = foreground_window.as_ref().map(|w| w.identity);
        let foreground_focused = foreground_window.as_ref().filter(|w| w.focused);
        let focused = foreground_focused.map(|window| FocusTarget {
            window: window.identity,
            token: None,
        });

        let retained: Vec<WindowIdentity> = windows.iter().map(|w| w.identity).collect();
        if let Ok(mut roots) = self.roots.lock() {
            roots.retain_identities(&retained);
            for window in &windows {
                roots.observe(window.observation(desktop.as_ref()));
            }
        }

        let target_pid = target_window
            .as_ref()
            .map(|w| w.identity.pid)
            .or_else(|| foreground.as_ref().map(|w| w.pid));
        let (backend_available, backend_detail) =
            self.backend_available(request.target_token.is_some() || request.target_role.is_some());
        let backend_available = backend_available && probe.ready && desktop.is_some();
        let backend_detail = backend_detail.or_else(|| {
            if desktop.is_none() || !probe.ready {
                probe.detail.clone()
            } else {
                None
            }
        });

        let owner = self.owner();
        let ledger_snap = self.input.ledger_snapshot(&owner);
        let cleanup = ledger_snap
            .as_ref()
            .map(|snap| snap.cleanup)
            .unwrap_or(CleanupState::NotNeeded);
        let input_ready = self.input.is_owner_ready(&owner);
        let session_id = self.current_session();

        let hit_occluder = hit.as_ref().and_then(|hit| {
            let identity = hit.root.or(hit.hit)?;
            let window = windows
                .iter()
                .find(|window| window.identity.is_same_lifetime(&identity));
            let mut occluder = Occluder::new(
                "window",
                window
                    .map(|window| window.title.clone())
                    .filter(|title| !title.is_empty()),
            );
            if let Some(window) = window {
                occluder = occluder.with_bounds(window.bounds);
            }
            Some(occluder)
        });
        let live = LiveDesktop {
            session_id,
            connected: self.probe.connected(),
            input_desktop: self.probe.input_desktop(),
            permission: self.probe.permission(target_pid),
            backend_available,
            backend_detail,
            input_ready,
            cleanup,
            desktop,
            now_ms: now_unix_ms(),
            current_observation_seq: Some(self.observation_seq()),
            target_window,
            foreground,
            focused,
            hit_test: hit,
            hit_occluder,
            target_element,
            sensitive_screen: false,
        };
        evaluate_preflight(&request, &live).into_canonical()
    }

    fn resolve_live_element(&self, token: &str) -> std::result::Result<LiveElement, UiaError> {
        let binding = self
            .uia
            .token_binding(token)?
            .ok_or_else(|| UiaError::UnknownToken(token.to_string()))?;
        let element =
            self.uia
                .resolve_bound(token, Some(&binding.look_id), Some(binding.generation))?;
        Ok(live_element_from_look(&element))
    }

    /// Run one native input batch through the ledger/service and map the
    /// outcome to structured evidence. Never retries after uncertain input.
    pub fn dispatch_input(
        &self,
        rung: Rung,
        action: &str,
        batch: &InputBatch,
    ) -> Result<ActionResult> {
        if !self.switches.native_input {
            return Err(ComputerError::ToolFailed(
                "native Windows input is disabled by SYSCITY_WINDOWS_NATIVE_INPUT=0".to_string(),
            ));
        }
        if let Err(error) = batch.validate_button_pairing() {
            let refusal = refusal_for_input_error(&error);
            return Ok(self.refusal_result(rung, &refusal, None, action));
        }
        let owner = self.owner();
        if !self.input.is_owner_ready(&owner) || !self.input.input_ready() {
            let refusal = PreflightRefusal::new(
                PreflightRefusalCode::InputNotReady,
                "held-input cleanup is pending, failed or unknown; input is blocked",
            );
            return Ok(self.refusal_result(rung, &refusal, None, action));
        }
        let outcome = match self.input.execute(&owner, batch) {
            Ok(outcome) => outcome,
            Err(error) => {
                let refusal = refusal_for_input_error(&error);
                let evidence = ActionEvidence::new(rung, ActionEffect::Refused)
                    .with_delivery(DeliveryDisposition::NotDelivered)
                    .with_recovery(refusal.recovery.clone())
                    .with_native_backend(self.input.backend_name())
                    .with_preflight_refusal(refusal.clone());
                let mut result = ActionResult::error(format!(
                    "refused: {}: {} — {}",
                    refusal.code.as_str(),
                    refusal.detail,
                    refusal.recovery
                ));
                result.evidence = Some(evidence);
                return Ok(result);
            }
        };
        let result = input_outcome_result(rung, &outcome);
        if outcome.disposition.may_have_mutated()
            || outcome.accepted.accepted > 0
            || !outcome.is_complete()
        {
            self.invalidate_observation();
            self.invalidate_uia_best_effort();
        } else {
            self.invalidate_observation();
        }
        Ok(result)
    }

    fn refusal_result(
        &self,
        rung: Rung,
        refusal: &PreflightRefusal,
        backend: Option<String>,
        action: &str,
    ) -> ActionResult {
        let mut evidence = ActionEvidence::new(rung, ActionEffect::Refused)
            .with_delivery(DeliveryDisposition::NotDelivered)
            .with_recovery(refusal.recovery.clone())
            .with_preflight_refusal(refusal.clone());
        if let Some(backend) = backend {
            evidence = evidence.with_native_backend(backend);
        }
        let mut result = ActionResult::error(format!(
            "refused: {}: {} — {}",
            refusal.code.as_str(),
            refusal.detail,
            refusal.recovery
        ));
        result.evidence = Some(evidence);
        result = result.with_data(serde_json::json!({
            "action": action,
            "refusal": {
                "code": refusal.code.as_str(),
                "detail": refusal.detail,
                "recovery": refusal.recovery,
            }
        }));
        result
    }

    /// Perform a semantic UIA action on a token from the snapshot cache.
    pub fn perform_ax_action(
        &self,
        target: &ActionTarget,
        action: AxAction,
    ) -> Result<ActionResult> {
        if !self.switches.native_uia {
            return Err(ComputerError::ToolFailed(
                "native Windows UIA is disabled by SYSCITY_WINDOWS_NATIVE_UIA=0".to_string(),
            ));
        }
        let Some(element) = target.element.as_ref() else {
            let refusal = PreflightRefusal::new(
                PreflightRefusalCode::TargetMissing,
                "semantic action requires a native UIA element token",
            );
            return Ok(self.refusal_result(Rung::AxAction, &refusal, None, action.as_str()));
        };
        let token = element.id.as_str();
        if !token.starts_with("uat_") {
            let refusal = PreflightRefusal::new(
                PreflightRefusalCode::TargetMissing,
                format!("element id {token:?} is not a native UIA token"),
            );
            return Ok(self.refusal_result(Rung::AxAction, &refusal, None, action.as_str()));
        }
        let binding = match self.uia.token_binding(token) {
            Ok(Some(binding)) => binding,
            Ok(None) => {
                let refusal = PreflightRefusal::new(
                    PreflightRefusalCode::StaleObservation,
                    format!("native UIA token {token} is no longer in the look store"),
                );
                return Ok(self.refusal_result(
                    Rung::AxAction,
                    &refusal,
                    Some(format!("uia:{}", self.uia.backend_name())),
                    action.as_str(),
                ));
            }
            Err(error) => {
                return Ok(self.uia_error_result(token, None, &error));
            }
        };
        let uia_action = match self.choose_uia_action(token, &action) {
            Ok(action) => action,
            Err(error) => return Ok(self.uia_error_result(token, None, &error)),
        };
        match self
            .uia
            .perform_bound(token, &binding.look_id, binding.generation, uia_action)
        {
            Ok(outcome) => {
                let result = uia_outcome_result(&outcome, self.uia.backend_name());
                if outcome.accepted {
                    self.invalidate_observation();
                    self.invalidate_uia_best_effort();
                }
                Ok(result)
            }
            Err(error) => {
                let (result, uncertain) =
                    self.uia_failure_result(token, Some(&binding.look_id), &error);
                if uncertain {
                    self.invalidate_observation();
                    self.recover_uia_error(&error);
                }
                Ok(result)
            }
        }
    }

    fn choose_uia_action(
        &self,
        token: &str,
        action: &AxAction,
    ) -> std::result::Result<UiaAction, UiaError> {
        let element = self.uia.resolve_token(token)?;
        map_uia_action(
            token,
            action,
            |pattern| element.node.supports(pattern),
            || self.uia.read_expanded(token),
        )
    }

    fn uia_error_result(
        &self,
        token: &str,
        look_id: Option<&str>,
        error: &UiaError,
    ) -> ActionResult {
        let (result, _) = self.uia_failure_result(token, look_id, error);
        result
    }

    fn uia_failure_result(
        &self,
        token: &str,
        look_id: Option<&str>,
        error: &UiaError,
    ) -> (ActionResult, bool) {
        let uncertain = uia_error_may_have_mutated(error);
        let delivery = if uncertain {
            DeliveryDisposition::DeliveryUncertain
        } else {
            DeliveryDisposition::NotDelivered
        };
        let effect = if uncertain {
            ActionEffect::Unverifiable
        } else {
            ActionEffect::Refused
        };
        let recovery = uia_error_recovery(error);
        let mut evidence = ActionEvidence::new(Rung::AxAction, effect)
            .with_delivery(delivery)
            .with_recovery(recovery)
            .with_dispatched(uncertain)
            .with_mutation_may_have_occurred(uncertain)
            .with_native_backend(format!("uia:{}", self.uia.backend_name()));
        if let UiaError::SensitiveTarget { .. } = error {
            evidence = evidence.with_preflight_refusal(PreflightRefusal::new(
                PreflightRefusalCode::TargetSensitive,
                error.to_string(),
            ));
        }
        let message = if uncertain {
            format!("native UIA outcome uncertain: {error} — {recovery}")
        } else {
            format!("refused: {error} — {recovery}")
        };
        let mut result = ActionResult::error(message);
        result.evidence = Some(evidence);
        result = result.with_data(serde_json::json!({
            "token": token,
            "look_id": look_id,
            "error": error.to_string(),
            "may_have_mutated": uncertain,
            "native_backend": self.uia.backend_name(),
        }));
        (result, uncertain)
    }

    fn recover_uia_error(&self, error: &UiaError) {
        let needs_restart = matches!(
            error,
            UiaError::BackendUnavailable(_)
                | UiaError::BackendClosed
                | UiaError::Timeout
                | UiaError::Cancelled
                | UiaError::WorkerGeneration { .. }
                | UiaError::Protocol(_)
                | UiaError::ProviderFailed(_)
                | UiaError::UnexpectedResponse(_)
        );
        if let Some(worker) = self.worker.as_ref() {
            if needs_restart {
                match worker.restart() {
                    Ok(generation) => {
                        if let Err(invalidate_error) = self.uia.invalidate_to_generation(generation)
                        {
                            tracing::warn!(
                                "native UIA look invalidation after worker restart failed: {invalidate_error}"
                            );
                        }
                        return;
                    }
                    Err(error) => {
                        tracing::warn!("native UIA worker restart failed: {error}");
                        self.invalidate_uia_best_effort();
                        return;
                    }
                }
            }
        }
        if needs_restart {
            self.invalidate_uia_best_effort();
        }
    }

    /// Drop native UIA looks when a mutation may have changed the tree. A
    /// failed look-store invalidation is logged; the observation epoch has
    /// still advanced so stale bindings cannot be replayed.
    fn invalidate_uia_best_effort(&self) {
        if let Some(worker) = self.worker.as_ref() {
            match worker.restart() {
                Ok(generation) => {
                    if let Err(error) = self.uia.invalidate_to_generation(generation) {
                        tracing::warn!(
                            "native UIA look invalidation after worker generation bump failed:                              {error}"
                        );
                    }
                    return;
                }
                Err(error) => {
                    tracing::warn!(
                        "native UIA worker generation bump failed; invalidating local looks: {error}"
                    );
                }
            }
        }
        if let Err(error) = self.uia.invalidate() {
            tracing::warn!("native UIA look invalidation failed: {error}");
        }
    }

    /// Release held input for the current owner.
    pub fn cleanup(&self) -> Result<()> {
        if !self.switches.native_input {
            return Ok(());
        }
        let report = self.input.cleanup(&self.owner());
        self.invalidate_observation();
        if report.state.blocks_new_input() {
            return Err(ComputerError::ToolFailed(format!(
                "held-input cleanup is {}: {}",
                report.state.as_str(),
                report
                    .detail
                    .unwrap_or_else(|| "release not confirmed".to_string())
            )));
        }
        Ok(())
    }

    pub fn cleanup_report(&self) -> Option<crate::platform_windows::input::HeldInputSnapshot> {
        self.input.ledger_snapshot(&self.owner())
    }

    /// Structural window admissibility for semantic actions: active, visible,
    /// not minimized and no elevated-target UIPI mismatch.
    pub fn structural_refusal(&self, pid: u32) -> Option<PreflightRefusal> {
        match self.probe.permission(Some(pid)) {
            PermissionState::Granted => {}
            PermissionState::Denied(detail) => {
                let code = if detail.to_ascii_lowercase().contains("uipi")
                    || detail.to_ascii_lowercase().contains("integrity")
                {
                    PreflightRefusalCode::UipiDenied
                } else {
                    PreflightRefusalCode::PermissionUnavailable
                };
                return Some(PreflightRefusal::new(code, detail));
            }
            PermissionState::Unknown => {
                return Some(PreflightRefusal::new(
                    PreflightRefusalCode::PermissionUnavailable,
                    "target process permission/integrity could not be established",
                ));
            }
        }
        let desktop = self.probe.input_desktop();
        if !desktop.is_interactive() {
            return Some(PreflightRefusal::new(
                PreflightRefusalCode::SecureDesktop,
                desktop.describe(),
            ));
        }
        None
    }
}

fn live_element_from_look(element: &LookElement) -> LiveElement {
    LiveElement {
        token: element.token.clone(),
        look_id: element.look_id.clone(),
        worker_generation: element.generation,
        window: element.target.identity,
        bounds: element.node.bounds.unwrap_or_else(|| Rect::new(0, 0, 0, 0)),
        role: element.node.control_type.clone(),
        label: element.node.name.clone(),
        enabled: element.node.enabled,
        sensitive: element.node.is_sensitive(),
    }
}

fn refusal_for_input_error(error: &InputError) -> PreflightRefusal {
    match error {
        InputError::NotReady | InputError::LedgerUnavailable => {
            PreflightRefusal::new(PreflightRefusalCode::InputNotReady, error.to_string())
        }
        InputError::BackendUnavailable(_) => {
            PreflightRefusal::new(PreflightRefusalCode::BackendUnavailable, error.to_string())
        }
        InputError::OutsideDesktop(_) | InputError::DeadlineExceeded => {
            PreflightRefusal::new(PreflightRefusalCode::GeometryChanged, error.to_string())
        }
        _ => PreflightRefusal::new(PreflightRefusalCode::TargetMissing, error.to_string()),
    }
}

fn input_outcome_result(rung: Rung, outcome: &InputOutcome) -> ActionResult {
    let accepted = outcome.accepted;
    let cleanup = outcome.cleanup;
    let detail = outcome.detail.clone();
    let backend = outcome.native_backend.clone();
    let dispatched = accepted.accepted > 0;
    let mutation = match outcome.disposition {
        InputDisposition::Complete => true,
        InputDisposition::Partial | InputDisposition::Uncertain => true,
        InputDisposition::NotDelivered => false,
        InputDisposition::TimedOut => accepted.accepted > 0,
    };
    let (effect, delivery) = match outcome.disposition {
        InputDisposition::Complete => {
            (ActionEffect::Unverifiable, DeliveryDisposition::DeliveredUnverified)
        }
        InputDisposition::Partial => {
            (ActionEffect::Partial, DeliveryDisposition::DeliveredUnverified)
        }
        InputDisposition::NotDelivered => {
            (ActionEffect::Refused, DeliveryDisposition::NotDelivered)
        }
        InputDisposition::Uncertain => {
            (ActionEffect::Unverifiable, DeliveryDisposition::DeliveryUncertain)
        }
        InputDisposition::TimedOut if accepted.accepted > 0 => {
            (ActionEffect::Partial, DeliveryDisposition::DeliveredUnverified)
        }
        InputDisposition::TimedOut => (ActionEffect::Refused, DeliveryDisposition::NotDelivered),
    };
    let complete = outcome.is_complete();
    let mut evidence = ActionEvidence::new(rung, effect)
        .with_delivery(delivery)
        .with_dispatched(dispatched || outcome.disposition == InputDisposition::Uncertain)
        .with_mutation_may_have_occurred(mutation)
        .with_accepted_prefix(accepted)
        .with_cleanup(cleanup)
        .with_native_backend(backend.clone());
    if !complete || cleanup.blocks_new_input() {
        let guidance = if cleanup.blocks_new_input() {
            "re-observe and resolve held-input cleanup before acting again; do not replay blindly"
        } else {
            "re-observe before retrying; partial or uncertain input is never replayed"
        };
        evidence = evidence.with_recovery(guidance);
    }
    let data = serde_json::json!({
        "native_backend": backend,
        "disposition": outcome.disposition.as_str(),
        "accepted": {
            "requested": accepted.requested,
            "accepted": accepted.accepted,
        },
        "cleanup": cleanup.as_str(),
        "detail": detail,
        "may_have_mutated": mutation,
        "pointer_after": outcome.pointer_after,
    });
    let message = format!(
        "native input {} ({}/{} accepted, cleanup {})",
        outcome.disposition.as_str(),
        accepted.accepted,
        accepted.requested,
        cleanup.as_str()
    );
    let mut result = if complete {
        ActionResult::success(message)
    } else {
        ActionResult::error(message)
    };
    result.evidence = Some(evidence);
    result.with_data(data)
}

fn uia_outcome_result(outcome: &UiaOutcome, backend: &str) -> ActionResult {
    let accepted = outcome.accepted;
    let partial = outcome
        .completed
        .zip(outcome.requested)
        .is_some_and(|(completed, requested)| completed < requested);
    let readback_unverified =
        matches!(outcome.readback, UiaReadback::Mismatch { .. } | UiaReadback::Failed(_));
    let (effect, delivery) = if !accepted {
        (ActionEffect::Refused, DeliveryDisposition::NotDelivered)
    } else if partial {
        (ActionEffect::Partial, DeliveryDisposition::DeliveredUnverified)
    } else if matches!(outcome.readback, UiaReadback::Verified) {
        (ActionEffect::Confirmed, DeliveryDisposition::DeliveredVerified)
    } else {
        (ActionEffect::Unverifiable, DeliveryDisposition::DeliveredUnverified)
    };
    let mut evidence = ActionEvidence::new(Rung::AxAction, effect)
        .with_delivery(delivery)
        .with_dispatched(accepted)
        .with_mutation_may_have_occurred(accepted)
        .with_native_backend(format!("uia:{backend}"));
    if let Some(completed) = outcome.completed {
        if let Some(requested) = outcome.requested {
            evidence = evidence.with_accepted_prefix(AcceptedInputPrefix::new(
                requested as usize,
                completed as usize,
            ));
        }
    }
    if partial || readback_unverified || matches!(outcome.readback, UiaReadback::Failed(_)) {
        evidence = evidence.with_recovery(
            "re-read the UI tree and inspect the element state; do not replay blindly",
        );
    }
    let data = serde_json::json!({
        "action": outcome.action,
        "token": outcome.token,
        "look_id": outcome.look_id,
        "generation": outcome.generation,
        "pattern": outcome.pattern.as_str(),
        "accepted": outcome.accepted,
        "readback": outcome.readback.as_str(),
        "completed": outcome.completed,
        "requested": outcome.requested,
        "detail": outcome.detail,
        "native_backend": backend,
    });
    let success = accepted && !partial && !readback_unverified;
    let mut result = if success {
        ActionResult::success(format!(
            "native UIA {} accepted (readback {})",
            outcome.action,
            outcome.readback.as_str()
        ))
    } else if accepted {
        ActionResult::error(format!(
            "native UIA {} provider accepted but action is not confirmed (readback {})",
            outcome.action,
            outcome.readback.as_str()
        ))
    } else {
        ActionResult::error(format!("native UIA {} was refused", outcome.action))
    };
    result.evidence = Some(evidence);
    result.with_data(data)
}

fn uia_error_may_have_mutated(error: &UiaError) -> bool {
    !matches!(
        error,
        UiaError::LookEvicted(_)
            | UiaError::UnknownToken(_)
            | UiaError::TokenLookMismatch { .. }
            | UiaError::LookGeneration { .. }
            | UiaError::TargetMissing(_)
            | UiaError::PatternUnsupported { .. }
            | UiaError::SensitiveTarget { .. }
            | UiaError::ReadOnly { .. }
            | UiaError::NotFocusable { .. }
            | UiaError::UnsupportedAction { .. }
            | UiaError::InvalidArgument(_)
            | UiaError::StoreUnavailable
    )
}

fn uia_error_recovery(error: &UiaError) -> &'static str {
    match error {
        UiaError::SensitiveTarget { .. } => {
            "ask the user to confirm this sensitive action explicitly"
        }
        UiaError::ReadOnly { .. } => "the element is read-only; use a different control",
        UiaError::NotFocusable { .. } => "the element cannot take keyboard focus",
        UiaError::UnsupportedAction { .. } => {
            "use an advertised UIA pattern or a visual context-menu gesture"
        }
        UiaError::PatternUnsupported { .. } => {
            "the element does not declare a supported UIA pattern; do not click blindly"
        }
        UiaError::UnknownToken(_)
        | UiaError::LookEvicted(_)
        | UiaError::TokenLookMismatch { .. }
        | UiaError::LookGeneration { .. } => "re-read the UI tree and use a fresh element token",
        _ => "re-observe before acting; never replay an uncertain semantic action",
    }
}

#[cfg(target_os = "windows")]
mod windows_probe {
    use super::*;
    use crate::platform_windows::uia_worker::{
        resolve_worker_program, ProcessUiaTransport, WorkerTransport, DEFAULT_WORKER_TIMEOUT_MS,
    };
    use crate::platform_windows::win32;
    use std::sync::OnceLock;

    fn from_native(info: win32::NativeWindowInfo) -> ProbeWindow {
        ProbeWindow {
            identity: info.identity,
            title: info.title,
            bounds: info.bounds,
            visible: info.visible,
            minimized: info.minimized,
            maximized: info.maximized,
            foreground: info.foreground,
            focused: info.focused,
            app_name: info.app_name,
            exe_path: info.exe_path,
        }
    }

    /// Win32-backed desktop probe.
    #[derive(Debug, Default)]
    pub struct WindowsDesktopProbe;

    impl DesktopProbe for WindowsDesktopProbe {
        fn desktop(&self) -> ProbeDesktop {
            let dpi = win32::ensure_process_dpi_awareness();
            let probe = win32::probe_displays(dpi);
            let ready = probe.dpi.ready && probe.all_scales_known && probe.desktop.is_some();
            ProbeDesktop {
                desktop: probe.desktop,
                ready,
                detail: probe.detail.or_else(|| {
                    if probe.dpi.ready {
                        None
                    } else {
                        Some(format!("DPI awareness is {:?}", probe.dpi))
                    }
                }),
            }
        }

        fn window(&self, hwnd: u64) -> Option<ProbeWindow> {
            win32::probe_window(hwnd).map(from_native)
        }

        fn windows(&self, limit: usize) -> Vec<ProbeWindow> {
            win32::enumerate_root_windows(limit)
                .into_iter()
                .map(from_native)
                .collect()
        }

        fn foreground(&self) -> Option<ProbeWindow> {
            win32::enumerate_root_windows(512)
                .into_iter()
                .find(|window| window.foreground)
                .map(from_native)
        }

        fn input_desktop(&self) -> InputDesktopKind {
            win32::probe_input_desktop().kind
        }

        fn permission(&self, target_pid: Option<u32>) -> PermissionState {
            win32::probe_permission(target_pid)
        }

        fn hit_test(&self, point: Point) -> Option<HitTestInfo> {
            Some(win32::hit_test_info(point))
        }
    }

    impl NativeRuntime {
        /// Build the live Win32 runtime using the native providers/backends.
        pub fn windows(switches: WindowsNativeSwitches) -> std::result::Result<Self, String> {
            let probe = Arc::new(WindowsDesktopProbe);
            let desktop_probe = probe.desktop();
            let placeholder =
                VirtualDesktop::from_geometry(crate::display::DisplayGeometry::new(vec![
                    crate::display::DisplayInfo::new(0, 0, 1, 1),
                ]))
                .map_err(|e| format!("failed to build display placeholder: {}", e.detail()))?;
            let initial = desktop_probe.desktop.unwrap_or(placeholder);
            let transport: Arc<dyn WorkerTransport> = if switches.uia_inprocess_fallback {
                tracing::warn!(
                    "[computer] SYSCITY_WINDOWS_UIA_INPROCESS is enabled: using the limited \
                     in-process MTA UIA worker fallback instead of syscity-uia-worker"
                );
                win32::com_uia_transport()
            } else {
                let current_exe = match std::env::current_exe() {
                    Ok(path) => Some(path),
                    Err(error) => {
                        tracing::warn!(
                            "[computer] could not resolve the current executable for UIA worker \
                             discovery: {error}"
                        );
                        None
                    }
                };
                let program = resolve_worker_program(
                    switches.uia_worker_program.as_deref(),
                    current_exe.as_deref(),
                );
                if program.exists() {
                    tracing::info!(
                        "[computer] using out-of-process UIA worker {}",
                        program.display()
                    );
                } else {
                    tracing::warn!(
                        "[computer] UIA worker executable {} was not found; native UIA calls \
                         will report unavailable until the worker binary is present",
                        program.display()
                    );
                }
                Arc::new(ProcessUiaTransport::with_command(program, DEFAULT_WORKER_TIMEOUT_MS))
            };
            let worker = Arc::new(WorkerClient::new(transport));
            let uia_backend = worker.clone() as Arc<dyn UiaBackend>;
            Ok(Self::new(
                switches,
                probe,
                win32::default_capture_providers(),
                initial,
                win32::sendinput_backend(),
                uia_backend,
                Some(worker),
            ))
        }
    }

    /// Process-wide shared runtime used by the adapter and platform tools.
    pub fn shared_windows_runtime() -> std::result::Result<Arc<NativeRuntime>, String> {
        static RUNTIME: OnceLock<std::result::Result<Arc<NativeRuntime>, String>> = OnceLock::new();
        match RUNTIME
            .get_or_init(|| NativeRuntime::windows(WindowsNativeSwitches::from_env()).map(Arc::new))
        {
            Ok(runtime) => Ok(runtime.clone()),
            Err(error) => Err(error.clone()),
        }
    }
}

#[cfg(target_os = "windows")]
pub use windows_probe::{shared_windows_runtime, WindowsDesktopProbe};

#[cfg(all(test, target_os = "windows"))]
mod live_qualification_probe_tests {
    use super::*;
    use crate::platform_windows::win32;

    fn skip_live(reason: String) {
        let required = std::env::var("SYSCITY_REQUIRE_LIVE_WINDOWS")
            .map(|value| {
                matches!(value.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on")
            })
            .unwrap_or(false);
        if required {
            panic!("LIVE QUALIFICATION FAILED (SYSCITY_REQUIRE_LIVE_WINDOWS): {reason}");
        }
        eprintln!("SKIP (live Windows qualification): {reason}");
    }

    /// Qualification probe for a real interactive Windows desktop.
    ///
    /// This is a read-only environment check: it never injects input and
    /// never mutates windows. On a headless service session, a locked
    /// workstation, or a host without per-monitor v2 DPI awareness it skips
    /// loudly instead of passing silently.
    #[test]
    fn live_windows_desktop_qualification_probe() {
        let dpi = win32::ensure_process_dpi_awareness();
        if !dpi.ready {
            skip_live(format!("per-monitor v2 DPI awareness unavailable: {}", dpi.detail));
            return;
        }

        let displays = win32::probe_displays(dpi.clone());
        let Some(desktop) = displays.desktop.clone() else {
            skip_live(format!(
                "physical display geometry unavailable: {}",
                displays
                    .detail
                    .as_deref()
                    .unwrap_or("EnumDisplayMonitors returned no usable desktop")
            ));
            return;
        };
        if !displays.all_scales_known {
            skip_live(format!(
                "per-monitor display scales unknown: {}",
                displays
                    .detail
                    .as_deref()
                    .unwrap_or("at least one monitor scale is missing")
            ));
            return;
        }

        let input_desktop = win32::probe_input_desktop();
        if !input_desktop.kind.is_interactive() {
            skip_live(input_desktop.kind.describe());
            return;
        }

        let permission = win32::probe_permission(None);
        if !permission.is_granted() {
            skip_live(format!("input permission unavailable: {}", permission.describe()));
            return;
        }

        assert!(
            !desktop.geometry.displays.is_empty(),
            "qualified display geometry must contain at least one display"
        );
        assert!(
            desktop.bounds.width > 0 && desktop.bounds.height > 0,
            "qualified virtual desktop must have a non-empty bounds rect"
        );
        let center = Point::new(
            desktop
                .bounds
                .x
                .saturating_add((desktop.bounds.width / 2) as i32),
            desktop
                .bounds
                .y
                .saturating_add((desktop.bounds.height / 2) as i32),
        );
        assert!(
            desktop.contains(center.x, center.y),
            "virtual desktop center {center:?} must lie inside bounds {:?}",
            desktop.bounds
        );

        let hit = win32::hit_test_info(center);
        if hit.hit.is_none() && hit.root.is_none() {
            skip_live(format!(
                "WindowFromPoint at virtual desktop center {center:?} resolved no visible window"
            ));
            return;
        }

        eprintln!(
            "live Windows qualification passed: {} display(s), awareness {}, input desktop {}, \
             permission {}",
            desktop.geometry.displays.len(),
            dpi.effective.as_str(),
            input_desktop.kind.describe(),
            permission.describe()
        );
    }
}

#[cfg(test)]
mod semantic_mapping_tests {
    use super::*;

    fn choose(
        patterns: &[UiaPatternKind],
        action: &AxAction,
        expanded: bool,
    ) -> std::result::Result<UiaAction, UiaError> {
        map_uia_action("uat_test", action, |pattern| patterns.contains(&pattern), || Ok(expanded))
    }

    #[test]
    fn press_prefers_invoke_then_toggle_selection_and_expand_state() {
        assert_eq!(
            choose(&[UiaPatternKind::Invoke, UiaPatternKind::Toggle], &AxAction::Press, false),
            Ok(UiaAction::Invoke)
        );
        assert_eq!(
            choose(&[UiaPatternKind::Toggle], &AxAction::Press, false),
            Ok(UiaAction::Toggle)
        );
        assert_eq!(
            choose(&[UiaPatternKind::SelectionItem], &AxAction::Press, false),
            Ok(UiaAction::Select)
        );
        assert_eq!(
            choose(&[UiaPatternKind::ExpandCollapse], &AxAction::Press, false),
            Ok(UiaAction::Expand)
        );
        assert_eq!(
            choose(&[UiaPatternKind::ExpandCollapse], &AxAction::Press, true),
            Ok(UiaAction::Collapse)
        );
        assert!(matches!(
            choose(&[], &AxAction::Press, false),
            Err(UiaError::PatternUnsupported {
                pattern: UiaPatternKind::Invoke,
                ..
            })
        ));
    }

    #[test]
    fn explicit_actions_require_their_pattern_or_refuse() {
        for (patterns, action, expected) in [
            (vec![UiaPatternKind::Invoke], AxAction::Invoke, UiaAction::Invoke),
            (vec![UiaPatternKind::Toggle], AxAction::Toggle, UiaAction::Toggle),
            (vec![UiaPatternKind::SelectionItem], AxAction::Select, UiaAction::Select),
            (
                vec![UiaPatternKind::SelectionItem],
                AxAction::AddToSelection,
                UiaAction::AddToSelection,
            ),
            (
                vec![UiaPatternKind::SelectionItem],
                AxAction::RemoveFromSelection,
                UiaAction::RemoveFromSelection,
            ),
            (vec![UiaPatternKind::ExpandCollapse], AxAction::Expand, UiaAction::Expand),
            (vec![UiaPatternKind::ExpandCollapse], AxAction::Collapse, UiaAction::Collapse),
            (
                vec![UiaPatternKind::Value],
                AxAction::SetValue { value: "x".into() },
                UiaAction::SetValue { value: "x".into() },
            ),
            (
                vec![UiaPatternKind::RangeValue],
                AxAction::SetValue { value: "2.5".into() },
                UiaAction::SetRangeValue { value: 2.5 },
            ),
            (vec![], AxAction::Focus, UiaAction::Focus),
        ] {
            assert_eq!(choose(&patterns, &action, false), Ok(expected), "{action:?}");
        }

        for action in [
            AxAction::Invoke,
            AxAction::Toggle,
            AxAction::Select,
            AxAction::AddToSelection,
            AxAction::RemoveFromSelection,
            AxAction::Expand,
            AxAction::Collapse,
            AxAction::SetValue { value: "x".into() },
        ] {
            assert!(
                matches!(choose(&[], &action, false), Err(UiaError::PatternUnsupported { .. })),
                "unsupported {action:?} must refuse"
            );
        }
        assert!(matches!(
            choose(
                &[UiaPatternKind::RangeValue],
                &AxAction::SetValue { value: "not-a-number".into() },
                false
            ),
            Err(UiaError::PatternUnsupported { .. })
        ));
    }

    #[test]
    fn semantic_scroll_maps_direction_and_requires_scroll_pattern() {
        for (direction, expected) in [
            (crate::types::ScrollDirection::Up, UiaScrollDirection::Up),
            (crate::types::ScrollDirection::Down, UiaScrollDirection::Down),
            (crate::types::ScrollDirection::Left, UiaScrollDirection::Left),
            (crate::types::ScrollDirection::Right, UiaScrollDirection::Right),
        ] {
            assert_eq!(
                choose(&[UiaPatternKind::Scroll], &AxAction::Scroll { direction }, false),
                Ok(UiaAction::Scroll {
                    direction: expected,
                    amount: UiaScrollAmount::LargeIncrement,
                    steps: 1,
                })
            );
        }
        assert!(matches!(
            choose(
                &[],
                &AxAction::Scroll {
                    direction: crate::types::ScrollDirection::Down
                },
                false
            ),
            Err(UiaError::PatternUnsupported {
                pattern: UiaPatternKind::Scroll,
                ..
            })
        ));
        assert_eq!(
            choose(&[UiaPatternKind::RangeValue], &AxAction::Increment, false),
            Ok(UiaAction::Increment)
        );
        assert_eq!(
            choose(&[UiaPatternKind::RangeValue], &AxAction::Decrement, false),
            Ok(UiaAction::Decrement)
        );
        for patterns in [
            vec![],
            vec![UiaPatternKind::ExpandCollapse],
            vec![UiaPatternKind::RangeValue],
        ] {
            assert!(
                matches!(
                    choose(&patterns, &AxAction::ShowMenu, false),
                    Err(UiaError::UnsupportedAction { .. })
                ),
                "ShowMenu has no standard UIA pattern and must refuse"
            );
        }
        for (patterns, action) in [(vec![], AxAction::Increment), (vec![], AxAction::Decrement)] {
            assert!(
                matches!(
                    choose(&patterns, &action, false),
                    Err(UiaError::PatternUnsupported { .. })
                ),
                "{action:?} without its required pattern must refuse"
            );
        }
    }
}
