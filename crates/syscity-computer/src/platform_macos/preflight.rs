//! Native macOS preflight: validate that an action planned against an
//! observation is still valid before anything is dispatched.
//!
//! Checks run in a fixed, fail-closed order, and a refusal never mutates the
//! screen (no auto-focus, no repair, no fallback):
//!
//! 1. permissions required by the action (P0 status);
//! 2. observation binding present and epoch still current;
//! 3. target snapshot matches the current observation;
//! 4. focus/frontmost app still matches for foreground input;
//! 5. display geometry, scale and target bounds unchanged;
//! 6. pixel-coordinate mapping known for pixel actions;
//! 7. pixel targets: AX element-at-position + window z-order occluder check;
//! 8. semantic targets: exact native AX look validation, never fuzzy.
//!
//! The native probe talks to AX/CGWindowList synchronously inside one
//! detached worker with an outer deadline; the evaluation itself is pure and
//! takes an injectable probe so every rule is testable without TCC.

#![allow(unsafe_code)]

use std::ffi::{c_char, c_void, CStr};
use std::time::Duration;

use crate::element_index::{ActionTarget, ResolvedElement};
use crate::platform_macos::{ax, capture};
use crate::{
    ComputerError, DeliveryMode, DesktopAction, MacosPermissionKind, Occluder, Point,
    PreflightRefusal, PreflightRequest, PreflightVerdict, Rect, Result, Rung,
};

/// Outer deadline for one native preflight evaluation.
const PREFLIGHT_TIMEOUT: Duration = Duration::from_millis(4000);

/// Observation facts the target's snapshot recorded, when the adapter still
/// has them. Passed separately from [`ObservationBinding`](crate::ObservationBinding)
/// because a screenshot binding and a tree snapshot can be different
/// observations.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct SnapshotMeta {
    pub app_pid: Option<i32>,
    pub window_number: Option<u64>,
}

/// One window in the on-screen window list, in front-to-back order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WindowAtPoint {
    pub window_number: u64,
    pub owner_pid: Option<i32>,
    pub owner_name: Option<String>,
    pub bounds: Option<Rect>,
    pub layer: i32,
}

/// Display geometry as plain values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DisplaySnapshot {
    pub display_id: u32,
    pub bounds: Rect,
    pub pixel_width: u32,
    pub pixel_height: u32,
}

/// The focused application as the platform reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FocusedApp {
    pub pid: Option<i32>,
    pub name: Option<String>,
    pub window_number: Option<u64>,
}

/// Platform queries the evaluation needs. The production implementation is
/// [`NativePreflightProbe`]; unit tests inject a fake.
pub(crate) trait PreflightProbe: Send + Sync {
    fn focused_app(&self) -> Result<Option<FocusedApp>>;
    fn validate_target(
        &self,
        app_name: Option<&str>,
        app_pid: Option<i32>,
        path: &[usize],
        expected: &ax::NativeLook,
    ) -> Result<ax::PathTarget>;
    fn element_at(&self, point: Point) -> Result<Option<ax::AxPointElement>>;
    fn windows_at(&self, point: Point) -> Result<Vec<WindowAtPoint>>;
    fn display_geometry(&self, display: Option<u32>) -> Option<DisplaySnapshot>;
}

/// Production probe backed by native AX, CGWindowList and CoreGraphics
/// display geometry.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct NativePreflightProbe;

impl PreflightProbe for NativePreflightProbe {
    fn focused_app(&self) -> Result<Option<FocusedApp>> {
        ax::focused_application_sync()
            .map(|app| {
                app.map(|app| FocusedApp {
                    pid: app.pid,
                    name: app.name,
                    window_number: app.window_number,
                })
            })
            .map_err(ax_probe_error)
    }

    fn validate_target(
        &self,
        app_name: Option<&str>,
        app_pid: Option<i32>,
        path: &[usize],
        expected: &ax::NativeLook,
    ) -> Result<ax::PathTarget> {
        ax::validate_target_blocking(app_name, app_pid, path, expected).map_err(ax_probe_error)
    }

    fn element_at(&self, point: Point) -> Result<Option<ax::AxPointElement>> {
        ax::element_at_position(point).map_err(ax_probe_error)
    }

    fn windows_at(&self, point: Point) -> Result<Vec<WindowAtPoint>> {
        windows_at_point(point)
    }

    fn display_geometry(&self, display: Option<u32>) -> Option<DisplaySnapshot> {
        capture::display_geometry_snapshot(display)
            .ok()
            .map(|geometry| DisplaySnapshot {
                display_id: geometry.display_id,
                bounds: geometry.bounds,
                pixel_width: geometry.pixel_width,
                pixel_height: geometry.pixel_height,
            })
    }
}

fn ax_probe_error(error: ax::AxError) -> ComputerError {
    match error {
        ax::AxError::PermissionDenied => ComputerError::PermissionMissing {
            kind: MacosPermissionKind::Accessibility,
        },
        ax::AxError::Timeout => ComputerError::Timeout,
        other => other.into_computer_error(),
    }
}

/// Evaluate one preflight request, fail-closed and without side effects.
///
/// Actions that take no fresh observation (screenshots, tree reads, process
/// queries, clipboard reads) pass through: their own dispatch reports the
/// precise failure, and nothing here can refuse them for a missing binding
/// they never needed.
pub(crate) fn evaluate_preflight(
    req: &PreflightRequest,
    status: &crate::platform_macos::permissions::MacosPermissionStatus,
    probe: &dyn PreflightProbe,
    snapshot: Option<SnapshotMeta>,
) -> Result<PreflightVerdict> {
    if !action_needs_fresh_observation(&req.action) {
        return Ok(PreflightVerdict::Proceed);
    }
    let point = action_point(&req.action, req.target.as_ref());
    let target_element = req
        .target
        .as_ref()
        .and_then(|target| target.element.as_ref());
    let rung_pixel = req.rung == Some(Rung::Pixel);

    // 1. Permissions required by the action and by the queries preflight
    //    itself must run.
    if let Some(kind) = super::required_permission_for_action(&req.action) {
        if !status.granted(kind) {
            return Ok(permission_refusal(kind));
        }
    }
    let needs_ax = target_element.is_some()
        || (rung_pixel && point.is_some())
        || matches!(
            req.action,
            DesktopAction::Click { .. }
                | DesktopAction::DoubleClick { .. }
                | DesktopAction::Hover { .. }
                | DesktopAction::PointerMove { .. }
                | DesktopAction::Type { .. }
                | DesktopAction::KeyPress { .. }
                | DesktopAction::Scroll { .. }
                | DesktopAction::Drag { .. }
        );
    if needs_ax && !status.accessibility {
        return Ok(permission_refusal(MacosPermissionKind::Accessibility));
    }

    // 2. Observation binding present and its epoch is still current.
    let Some(binding) = req.binding.as_ref() else {
        return Ok(refuse(
            "stale_observation",
            "there is no observation binding for this action — take a screenshot or read the \
             UI tree first, then re-plan; the action was not sent",
            None,
            None,
        ));
    };
    if let Some(current_epoch) = req.current_epoch {
        if req.expected_epoch != current_epoch {
            return Ok(refuse(
                "stale_observation",
                "the screen changed after the observation this action was planned against \
                 (another action was dispatched) — re-observe with a screenshot or UI-tree read \
                 and re-plan; the action was not sent",
                None,
                None,
            ));
        }
    }
    if let (Some(target_snapshot), Some(binding_snapshot)) =
        (req.target.as_ref().and_then(|target| target.snapshot), binding.snapshot_id)
    {
        if target_snapshot != binding_snapshot {
            return Ok(refuse(
                "target_missing",
                "the element id belongs to an older UI tree than the current observation — \
                 re-read the UI tree and act on a fresh element id; no fuzzy relocation was \
                 attempted and the action was not sent",
                None,
                None,
            ));
        }
    }

    // 3. Target application/window still exists is proven by semantic
    //    validation below (step 8); the foreground-focus check follows.

    // 4. Focus/frontmost application still matches for foreground input.
    if foreground_focus_required(req) {
        let current = probe.focused_app()?;
        let expected_pid = binding
            .app_pid
            .or_else(|| snapshot.and_then(|snapshot| snapshot.app_pid));
        let expected_name = binding.app_name.as_deref();
        let current_app = current.as_ref().and_then(|app| app.name.clone());
        if expected_pid.is_none() && expected_name.is_none() {
            return Ok(refuse(
                "focus_changed",
                "the observation did not record which application was frontmost, so focus \
                 cannot be verified for a foreground action — re-observe the screen, then \
                 re-plan; the action was not sent",
                current_app,
                None,
            ));
        }
        let matches = match current.as_ref() {
            Some(current) => match (expected_pid, current.pid) {
                (Some(expected), Some(actual)) => expected == actual,
                _ => match (expected_name, current.name.as_deref()) {
                    (Some(expected), Some(actual)) => app_names_equal(expected, actual),
                    _ => false,
                },
            },
            None => false,
        };
        if !matches {
            let recovery = match &current_app {
                Some(app) => format!(
                    "focus moved to {app:?} since this observation — re-observe the screen \
                     before acting; foreground input will not be sent to a different \
                     application and the session will not switch focus for you"
                ),
                None => "no frontmost application could be established — re-observe the \
                         screen; the action was not sent"
                    .to_string(),
            };
            return Ok(refuse("focus_changed", recovery, current_app, None));
        }
    }

    // 5. Geometry: display identity, bounds, pixel dimensions / scale, and
    //    the target's bounds remain consistent with the observation.
    let Some(observed_bounds) = binding.display_bounds else {
        return Ok(refuse(
            "geometry_changed",
            "the observation did not record the display geometry — take a fresh screenshot so \
             coordinates can be mapped to the current display; the action was not sent",
            None,
            None,
        ));
    };
    let Some(current_geometry) = probe.display_geometry(binding.display_id) else {
        return Ok(refuse(
            "geometry_changed",
            "the current display geometry could not be read — check that the display is awake \
             and attached, then take a fresh screenshot; the action was not sent",
            None,
            None,
        ));
    };
    if let Some(observed_id) = binding.display_id {
        if current_geometry.display_id != observed_id {
            return Ok(refuse(
                "geometry_changed",
                "the target display changed since the observation — take a fresh screenshot and \
                 re-plan on the current display; the action was not sent",
                None,
                None,
            ));
        }
    }
    if current_geometry.bounds != observed_bounds
        || binding
            .display_pixel_width
            .is_some_and(|width| width != current_geometry.pixel_width)
        || binding
            .display_pixel_height
            .is_some_and(|height| height != current_geometry.pixel_height)
    {
        return Ok(refuse(
            "geometry_changed",
            "the display bounds or scale changed since the observation — take a fresh \
             screenshot and re-plan against the new geometry; the action was not sent",
            None,
            None,
        ));
    }
    if let Some(point) = point {
        if !rect_contains(observed_bounds, point) {
            return Ok(refuse(
                "geometry_changed",
                "the target point lies outside the observed display bounds — re-observe and \
                 choose a point inside the current display; the action was not sent",
                None,
                None,
            ));
        }
    }
    if let Some(element) = target_element {
        if let Some(bounds) = element.bounds {
            if !rects_intersect(observed_bounds, bounds) {
                return Ok(refuse(
                    "geometry_changed",
                    "the target element lies outside the observed display bounds — re-read the \
                     UI tree and re-plan against the current geometry; the action was not sent",
                    None,
                    None,
                ));
            }
        }
    }

    // 6. Coordinate mapping must be known for a pixel-coordinate action.
    if rung_pixel && point.is_some() && !binding.coordinate_space_known {
        return Ok(refuse(
            "geometry_changed",
            "the coordinate mapping for the observed capture is unknown — take a fresh \
             screenshot so screenshot pixels map to screen points, then re-plan; the action \
             was not sent",
            None,
            None,
        ));
    }

    // 7. Pixel target: AX hit-test plus the on-screen window stack.
    if rung_pixel {
        if let Some(point) = point {
            let Some(hit) = probe.element_at(point)? else {
                return Ok(refuse(
                    "target_missing",
                    "the accessibility hit test found no element at the target point (it may be \
                     outside every window or the display is not ready) — re-observe and re-plan; \
                     the action was not sent",
                    None,
                    None,
                ));
            };
            if let Some(element) = target_element {
                if !hit_matches_element(&hit, element) {
                    let occluder = hit_occluder(&hit);
                    return Ok(refuse(
                        "occluded",
                        format!(
                            "{} is at the target point instead of the target element — \
                             dismiss or move it, re-observe, then re-plan; the action was not sent",
                            occluder.summary()
                        ),
                        None,
                        Some(occluder),
                    ));
                }
            }
            let windows = probe.windows_at(point)?;
            if let Some(top) = windows.first() {
                let expected_pid = snapshot
                    .and_then(|snapshot| snapshot.app_pid)
                    .or(binding.app_pid)
                    .or(hit.pid);
                let expected_window = snapshot
                    .and_then(|snapshot| snapshot.window_number)
                    .or(binding.window_number);
                let pid_changed = matches!(
                    (expected_pid, top.owner_pid),
                    (Some(expected), Some(actual)) if expected != actual
                );
                // A normal-layer window differing from the observed window
                // means the window at the point was replaced. Menus, popovers
                // and other transient same-app layers are allowed when the AX
                // hit already matched the target element.
                let window_changed = top.layer == 0
                    && expected_window.is_some_and(|expected| expected != top.window_number);
                if pid_changed || window_changed {
                    let mut occluder = Occluder::new(
                        "CGWindow",
                        top.owner_name
                            .clone()
                            .or_else(|| Some(format!("window {}", top.window_number))),
                    );
                    if let Some(bounds) = top.bounds {
                        occluder = occluder.with_bounds(bounds);
                    }
                    return Ok(refuse(
                        "occluded",
                        format!(
                            "another window ({}) covers the target point — dismiss or move it, \
                             re-observe, then re-plan; the action was not sent",
                            occluder.summary()
                        ),
                        top.owner_name.clone(),
                        Some(occluder),
                    ));
                }
            }
        }
    }

    // 8. Semantic target: exact native AX look validation. A changed node is
    //    refused as target_missing — never relocated by fuzzy match.
    if let Some(element) = target_element {
        if element.path.is_empty() {
            return Ok(refuse(
                "target_missing",
                "the element has no addressable accessibility path — re-read the UI tree and use \
                 a fresh element id; the action was not sent",
                None,
                None,
            ));
        }
        let app_name = req.target.as_ref().and_then(|target| target.app.as_deref());
        let snapshot_pid = snapshot.and_then(|snapshot| snapshot.app_pid);
        let binding_matches_target_app = match (app_name, binding.app_name.as_deref()) {
            (Some(app), Some(binding_app)) => app_names_equal(app, binding_app),
            (Some(_), None) => true,
            (None, _) => true,
        };
        let look_pid =
            snapshot_pid.or_else(|| binding.app_pid.filter(|_| binding_matches_target_app));
        let look_window = snapshot
            .and_then(|snapshot| snapshot.window_number)
            .or_else(|| binding.window_number.filter(|_| binding_matches_target_app));
        let expected = ax::NativeLook {
            pid: look_pid,
            window_number: look_window,
            role: element.role.clone(),
            label: element.label.clone(),
            bounds: element.bounds,
        };
        match probe.validate_target(app_name, look_pid, &element.path, &expected) {
            Ok(_) => {}
            Err(ComputerError::PermissionMissing {
                kind: MacosPermissionKind::Accessibility,
            })
            | Err(ComputerError::AccessibilityDenied) => {
                return Ok(permission_refusal(MacosPermissionKind::Accessibility));
            }
            Err(ComputerError::Timeout) => return Err(ComputerError::Timeout),
            Err(error) => {
                tracing::debug!(
                    error = %error,
                    "preflight semantic target is stale"
                );
                return Ok(refuse(
                    "target_missing",
                    format!(
                        "the element is no longer the element the snapshot named ({error}) — \
                         re-read the UI tree and act on a fresh element id; no fuzzy relocation \
                         was attempted and the action was not sent"
                    ),
                    None,
                    None,
                ));
            }
        }
    } else if req.rung == Some(Rung::AxAction) {
        return Ok(refuse(
            "target_missing",
            "an accessibility action needs an element target — resolve a fresh element id and \
             retry; the action was not sent",
            None,
            None,
        ));
    }

    Ok(PreflightVerdict::Proceed)
}

/// Run the native preflight on a detached, deadline-bounded worker.
pub(crate) async fn run_preflight(
    req: PreflightRequest,
    status: crate::platform_macos::permissions::MacosPermissionStatus,
    snapshot: Option<SnapshotMeta>,
) -> Result<PreflightVerdict> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("macos-preflight".to_string())
        .spawn(move || {
            let probe = NativePreflightProbe;
            let result = evaluate_preflight(&req, &status, &probe, snapshot);
            let _ = tx.send(result);
        })
        .map_err(|error| {
            ComputerError::Other(format!("could not start the macOS preflight worker: {error}"))
        })?;
    match tokio::time::timeout(PREFLIGHT_TIMEOUT, rx).await {
        Ok(Ok(result)) => result,
        Ok(Err(_)) => Err(ComputerError::Other(
            "the macOS preflight worker stopped before answering".to_string(),
        )),
        Err(_) => Err(ComputerError::Timeout),
    }
}

/// Whether this action must be planned against a fresh observation.
fn action_needs_fresh_observation(action: &DesktopAction) -> bool {
    matches!(
        action,
        DesktopAction::Click { .. }
            | DesktopAction::DoubleClick { .. }
            | DesktopAction::Hover { .. }
            | DesktopAction::PointerMove { .. }
            | DesktopAction::Type { .. }
            | DesktopAction::KeyPress { .. }
            | DesktopAction::Scroll { .. }
            | DesktopAction::Drag { .. }
            | DesktopAction::LaunchApp { .. }
            | DesktopAction::ActivateWindow { .. }
            | DesktopAction::CloseWindow { .. }
            | DesktopAction::MoveWindow { .. }
            | DesktopAction::ResizeWindow { .. }
            | DesktopAction::MinimizeWindow { .. }
            | DesktopAction::MaximizeWindow { .. }
    )
}

/// Whether a foreground focus comparison is required for this action.
///
/// Background delivery and accessibility/page actions act on a named element
/// without claiming focus; foreground pointer and keyboard delivery land in
/// whatever holds focus, so it must still be the observed app.
fn foreground_focus_required(req: &PreflightRequest) -> bool {
    if req.delivery == DeliveryMode::Background {
        return false;
    }
    if matches!(req.rung, Some(Rung::AxAction | Rung::Page)) {
        return false;
    }
    matches!(
        req.action,
        DesktopAction::Click { .. }
            | DesktopAction::DoubleClick { .. }
            | DesktopAction::Hover { .. }
            | DesktopAction::PointerMove { .. }
            | DesktopAction::Type { .. }
            | DesktopAction::KeyPress { .. }
            | DesktopAction::Scroll { .. }
            | DesktopAction::Drag { .. }
    )
}

/// The screen point a pointer action will land on, when it has one.
fn action_point(action: &DesktopAction, target: Option<&ActionTarget>) -> Option<Point> {
    let from_target = || target.and_then(target_point);
    match action {
        DesktopAction::Click { .. }
        | DesktopAction::DoubleClick { .. }
        | DesktopAction::Hover { .. }
        | DesktopAction::Scroll { .. }
        | DesktopAction::Drag { .. }
        | DesktopAction::Type { .. } => from_target(),
        DesktopAction::PointerMove { to } => Some(*to),
        _ => None,
    }
}

fn target_point(target: &ActionTarget) -> Option<Point> {
    target.point.or_else(|| {
        let bounds = target.element.as_ref().and_then(|element| element.bounds)?;
        let center_x = bounds.x.saturating_add((bounds.width / 2) as i32);
        let center_y = bounds.y.saturating_add((bounds.height / 2) as i32);
        Some(Point::new(center_x, center_y))
    })
}

fn hit_matches_element(hit: &ax::AxPointElement, element: &ResolvedElement) -> bool {
    if !hit.role.eq_ignore_ascii_case(&element.role) {
        return false;
    }
    match (hit.label.as_deref(), element.label.as_deref()) {
        (Some(hit_label), Some(target_label)) => hit_label == target_label,
        (None, None) => match (hit.bounds, element.bounds) {
            (Some(hit_bounds), Some(target_bounds)) => hit_bounds == target_bounds,
            _ => true,
        },
        _ => true,
    }
}

fn hit_occluder(hit: &ax::AxPointElement) -> Occluder {
    let mut occluder = Occluder::new(hit.role.clone(), hit.label.clone());
    if let Some(bounds) = hit.bounds {
        occluder = occluder.with_bounds(bounds);
    }
    occluder
}

fn app_names_equal(left: &str, right: &str) -> bool {
    fn normalize(name: &str) -> String {
        let trimmed = name.trim();
        let stem = trimmed
            .strip_suffix(".app")
            .or_else(|| trimmed.strip_suffix(".APP"))
            .unwrap_or(trimmed);
        stem.to_ascii_lowercase()
    }
    normalize(left) == normalize(right)
}

fn rect_contains(rect: Rect, point: Point) -> bool {
    let right = rect.x as i64 + rect.width as i64;
    let bottom = rect.y as i64 + rect.height as i64;
    let x = point.x as i64;
    let y = point.y as i64;
    x >= rect.x as i64 && y >= rect.y as i64 && x < right && y < bottom
}

fn rects_intersect(a: Rect, b: Rect) -> bool {
    let a_right = a.x as i64 + a.width as i64;
    let a_bottom = a.y as i64 + a.height as i64;
    let b_right = b.x as i64 + b.width as i64;
    let b_bottom = b.y as i64 + b.height as i64;
    (a.x as i64) < b_right
        && (b.x as i64) < a_right
        && (a.y as i64) < b_bottom
        && (b.y as i64) < a_bottom
}

fn refuse(
    code: &str,
    recovery: impl Into<String>,
    current_app: Option<String>,
    occluder: Option<Occluder>,
) -> PreflightVerdict {
    PreflightVerdict::Refused(
        PreflightRefusal::new(code, recovery)
            .with_current_app(current_app)
            .with_occluder(occluder),
    )
}

fn permission_refusal(kind: MacosPermissionKind) -> PreflightVerdict {
    let recovery = format!(
        "grant macOS {} permission in System Settings → {}, then restart the gateway if the \
         grant does not take effect; the action was not sent",
        kind.display_name(),
        kind.settings_pane()
    );
    PreflightVerdict::Refused(PreflightRefusal::new("permission_missing", recovery))
}

// ── CGWindowListCopyWindowInfo (z-order + window bounds) ────────────────

type CFTypeRef = *const c_void;
type CFArrayRef = *const c_void;
type CFDictionaryRef = *const c_void;
type CFStringRef = *const c_void;

const CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
const K_CG_WINDOW_LIST_ON_SCREEN_ONLY: u32 = 1 << 0;
const K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS: u32 = 1 << 4;
const K_CG_NULL_WINDOW_ID: u32 = 0;
const CF_NUMBER_SINT64: i32 = 4;
const CF_NUMBER_DOUBLE: i32 = 13;

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGWindowListCopyWindowInfo(option: u32, relative_to_window: u32) -> CFArrayRef;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFRelease(value: CFTypeRef);
    fn CFGetTypeID(value: CFTypeRef) -> usize;
    fn CFStringGetTypeID() -> usize;
    fn CFNumberGetTypeID() -> usize;
    fn CFStringCreateWithCString(
        allocator: *const c_void,
        string: *const c_char,
        encoding: u32,
    ) -> CFStringRef;
    fn CFStringGetLength(string: CFStringRef) -> isize;
    fn CFStringGetCString(
        string: CFStringRef,
        buffer: *mut c_char,
        buffer_size: isize,
        encoding: u32,
    ) -> u8;
    fn CFArrayGetCount(array: CFArrayRef) -> isize;
    fn CFArrayGetValueAtIndex(array: CFArrayRef, index: isize) -> CFTypeRef;
    fn CFDictionaryGetValue(dictionary: CFDictionaryRef, key: *const c_void) -> CFTypeRef;
    fn CFNumberGetValue(number: CFTypeRef, kind: i32, value: *mut c_void) -> u8;
}

fn windows_at_point(point: Point) -> Result<Vec<WindowAtPoint>> {
    // SAFETY: the window list is a +1 CFArray copied here and released before
    // returning; every dictionary/array/value pointer is used only while the
    // owned array is alive, and string keys are created and released inside
    // `dict_value`.
    unsafe {
        let array = CGWindowListCopyWindowInfo(
            K_CG_WINDOW_LIST_ON_SCREEN_ONLY | K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS,
            K_CG_NULL_WINDOW_ID,
        );
        if array.is_null() {
            return Err(ComputerError::Other(
                "CGWindowListCopyWindowInfo returned no window list".to_string(),
            ));
        }
        let result: std::result::Result<Vec<WindowAtPoint>, ComputerError> = {
            let count = CFArrayGetCount(array);
            let mut windows = Vec::new();
            for index in 0..count {
                let dictionary = CFArrayGetValueAtIndex(array, index);
                if dictionary.is_null() {
                    continue;
                }
                let Some(window_number) = dict_i64(dictionary, "kCGWindowNumber") else {
                    continue;
                };
                if window_number < 0 {
                    continue;
                }
                let layer = dict_i64(dictionary, "kCGWindowLayer").unwrap_or(0) as i32;
                let alpha = dict_double(dictionary, "kCGWindowAlpha").unwrap_or(1.0);
                if alpha <= 0.0 {
                    continue;
                }
                let bounds = dict_rect(dictionary, "kCGWindowBounds");
                if let Some(bounds) = bounds {
                    if !rect_contains(bounds, point) {
                        continue;
                    }
                }
                let owner_pid = dict_i64(dictionary, "kCGWindowOwnerPID")
                    .and_then(|pid| i32::try_from(pid).ok());
                let owner_name = dict_string(dictionary, "kCGWindowOwnerName");
                windows.push(WindowAtPoint {
                    window_number: window_number as u64,
                    owner_pid,
                    owner_name,
                    bounds,
                    layer,
                });
            }
            Ok(windows)
        };
        CFRelease(array);
        result
    }
}

/// Create a temporary CFString key for one dictionary lookup.
unsafe fn cf_string(text: &str) -> CFStringRef {
    CFStringCreateWithCString(
        std::ptr::null(),
        text.as_ptr() as *const c_char,
        CF_STRING_ENCODING_UTF8,
    )
}

unsafe fn dict_value(dictionary: CFDictionaryRef, key: &str) -> CFTypeRef {
    let key_ref = cf_string(key);
    if key_ref.is_null() {
        return std::ptr::null();
    }
    let value = CFDictionaryGetValue(dictionary, key_ref);
    CFRelease(key_ref);
    value
}

unsafe fn dict_i64(dictionary: CFDictionaryRef, key: &str) -> Option<i64> {
    let value = dict_value(dictionary, key);
    if value.is_null() || CFGetTypeID(value) != CFNumberGetTypeID() {
        return None;
    }
    let mut out: i64 = 0;
    if CFNumberGetValue(value, CF_NUMBER_SINT64, &mut out as *mut i64 as *mut c_void) == 0 {
        return None;
    }
    Some(out)
}

unsafe fn dict_double(dictionary: CFDictionaryRef, key: &str) -> Option<f64> {
    let value = dict_value(dictionary, key);
    if value.is_null() || CFGetTypeID(value) != CFNumberGetTypeID() {
        return None;
    }
    let mut out: f64 = 0.0;
    if CFNumberGetValue(value, CF_NUMBER_DOUBLE, &mut out as *mut f64 as *mut c_void) == 0 {
        return None;
    }
    Some(out)
}

unsafe fn dict_string(dictionary: CFDictionaryRef, key: &str) -> Option<String> {
    let value = dict_value(dictionary, key);
    if value.is_null() || CFGetTypeID(value) != CFStringGetTypeID() {
        return None;
    }
    let length = CFStringGetLength(value);
    if length <= 0 {
        return Some(String::new());
    }
    let size = (length as usize).saturating_mul(4).saturating_add(1);
    let mut buffer = vec![0i8; size];
    if CFStringGetCString(
        value,
        buffer.as_mut_ptr() as *mut c_char,
        buffer.len() as isize,
        CF_STRING_ENCODING_UTF8,
    ) == 0
    {
        return None;
    }
    Some(
        CStr::from_ptr(buffer.as_ptr() as *const c_char)
            .to_string_lossy()
            .into_owned(),
    )
}

unsafe fn dict_rect(dictionary: CFDictionaryRef, key: &str) -> Option<Rect> {
    let bounds = dict_value(dictionary, key);
    if bounds.is_null() {
        return None;
    }
    let x = dict_double(bounds, "X")?;
    let y = dict_double(bounds, "Y")?;
    let width = dict_double(bounds, "Width")?;
    let height = dict_double(bounds, "Height")?;
    if width <= 0.0 || height <= 0.0 {
        return None;
    }
    Some(Rect::new(
        x.round() as i32,
        y.round() as i32,
        width.round().max(1.0) as u32,
        height.round().max(1.0) as u32,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::element_index::{ActionTarget, ResolvedElement};
    use crate::platform_macos::permissions::MacosPermissionStatus;
    use crate::{
        ClickTarget, ComputerAdapter, DeliveryMode, MouseButton, ObservationBinding, Point,
        PreflightRequest, Tri,
    };
    use std::sync::Mutex;

    fn all_granted() -> MacosPermissionStatus {
        MacosPermissionStatus {
            accessibility: true,
            screen_recording: true,
            post_event: true,
            listen_event: true,
        }
    }

    fn binding() -> ObservationBinding {
        ObservationBinding {
            snapshot_id: Some(7),
            observation_seq: 3,
            app_pid: Some(100),
            app_name: Some("Notes".to_string()),
            window_number: Some(55),
            display_id: Some(1),
            display_bounds: Some(Rect::new(0, 0, 1440, 900)),
            coordinate_space_known: true,
            captured_at_ms: 1,
            backend: Some("native".to_string()),
            display_pixel_width: Some(2880),
            display_pixel_height: Some(1800),
        }
    }

    fn click_target() -> ActionTarget {
        ActionTarget {
            point: Some(Point::new(200, 150)),
            element: Some(ResolvedElement {
                id: "e1".to_string(),
                role: "AXButton".to_string(),
                label: Some("Save".to_string()),
                center: Some(Point::new(200, 150)),
                bounds: Some(Rect::new(180, 140, 40, 20)),
                path: vec![0, 1],
                actions: None,
                enabled: Tri::Known(true),
            }),
            app: Some("Notes".to_string()),
            snapshot: Some(7),
        }
    }

    fn click_request(rung: Rung) -> PreflightRequest {
        PreflightRequest {
            action: DesktopAction::Click {
                target: ClickTarget::Coordinate(Point::new(200, 150)),
                button: MouseButton::Left,
            },
            target: Some(click_target()),
            binding: Some(binding()),
            expected_epoch: 4,
            current_epoch: Some(4),
            delivery: DeliveryMode::Foreground,
            rung: Some(rung),
        }
    }

    struct FakeProbe {
        focused: Mutex<Option<FocusedApp>>,
        hit: Mutex<Option<ax::AxPointElement>>,
        windows: Mutex<Vec<WindowAtPoint>>,
        geometry: Mutex<Option<DisplaySnapshot>>,
        validated: Mutex<Vec<(Option<String>, Option<i32>, Vec<usize>, ax::NativeLook)>>,
        validation_error: Mutex<Option<ax::AxError>>,
        focused_error: Mutex<Option<String>>,
    }

    impl FakeProbe {
        fn healthy() -> Self {
            Self {
                focused: Mutex::new(Some(FocusedApp {
                    pid: Some(100),
                    name: Some("Notes".to_string()),
                    window_number: Some(55),
                })),
                hit: Mutex::new(Some(ax::AxPointElement {
                    role: "AXButton".to_string(),
                    label: Some("Save".to_string()),
                    bounds: Some(Rect::new(180, 140, 40, 20)),
                    pid: Some(100),
                    app_name: Some("Notes".to_string()),
                })),
                windows: Mutex::new(vec![WindowAtPoint {
                    window_number: 55,
                    owner_pid: Some(100),
                    owner_name: Some("Notes".to_string()),
                    bounds: Some(Rect::new(0, 0, 1440, 900)),
                    layer: 0,
                }]),
                geometry: Mutex::new(Some(DisplaySnapshot {
                    display_id: 1,
                    bounds: Rect::new(0, 0, 1440, 900),
                    pixel_width: 2880,
                    pixel_height: 1800,
                })),
                validated: Mutex::new(Vec::new()),
                validation_error: Mutex::new(None),
                focused_error: Mutex::new(None),
            }
        }
    }

    impl PreflightProbe for FakeProbe {
        fn focused_app(&self) -> Result<Option<FocusedApp>> {
            if let Some(error) = self.focused_error.lock().unwrap().clone() {
                return Err(ComputerError::Other(error));
            }
            Ok(self.focused.lock().unwrap().clone())
        }

        fn validate_target(
            &self,
            app_name: Option<&str>,
            app_pid: Option<i32>,
            path: &[usize],
            expected: &ax::NativeLook,
        ) -> Result<ax::PathTarget> {
            self.validated.lock().unwrap().push((
                app_name.map(String::from),
                app_pid,
                path.to_vec(),
                expected.clone(),
            ));
            if let Some(error) = self.validation_error.lock().unwrap().clone() {
                return Err(ax_probe_error(error));
            }
            Ok(ax::PathTarget {
                element: 1,
                app_pid: Some(100),
                app_name: Some("Notes".to_string()),
                window_number: Some(55),
                path: path.to_vec(),
            })
        }

        fn element_at(&self, _point: Point) -> Result<Option<ax::AxPointElement>> {
            Ok(self.hit.lock().unwrap().clone())
        }

        fn windows_at(&self, _point: Point) -> Result<Vec<WindowAtPoint>> {
            Ok(self.windows.lock().unwrap().clone())
        }

        fn display_geometry(&self, _display: Option<u32>) -> Option<DisplaySnapshot> {
            *self.geometry.lock().unwrap()
        }
    }

    fn assert_refused(verdict: PreflightVerdict, code: &str) -> PreflightRefusal {
        match verdict {
            PreflightVerdict::Refused(refusal) => {
                assert_eq!(refusal.code, code, "{refusal:?}");
                refusal
            }
            PreflightVerdict::Proceed => panic!("expected refusal {code}, got Proceed"),
        }
    }

    #[test]
    fn a_fresh_semantic_and_pixel_action_proceeds() {
        let probe = FakeProbe::healthy();
        let req = click_request(Rung::Pixel);
        let verdict = evaluate_preflight(
            &req,
            &all_granted(),
            &probe,
            Some(SnapshotMeta {
                app_pid: Some(100),
                window_number: Some(55),
            }),
        )
        .unwrap();
        assert_eq!(verdict, PreflightVerdict::Proceed);
        // The semantic look validated the exact pid/window/role/label/bounds.
        let validated = probe.validated.lock().unwrap();
        assert_eq!(validated.len(), 1);
        assert_eq!(validated[0].1, Some(100));
        assert_eq!(validated[0].3.role, "AXButton");
        assert_eq!(validated[0].3.window_number, Some(55));
    }

    #[test]
    fn missing_binding_is_refused_as_stale_and_nothing_runs() {
        let probe = FakeProbe::healthy();
        let mut req = click_request(Rung::Pixel);
        req.binding = None;
        let refusal = assert_refused(
            evaluate_preflight(&req, &all_granted(), &probe, None).unwrap(),
            "stale_observation",
        );
        assert!(
            refusal.recovery.contains("re-observe") || refusal.recovery.contains("observation")
        );
        assert!(probe.validated.lock().unwrap().is_empty());
    }

    #[test]
    fn epoch_mismatch_is_refused_as_stale_observation() {
        let probe = FakeProbe::healthy();
        let mut req = click_request(Rung::Pixel);
        req.expected_epoch = 3;
        req.current_epoch = Some(4);
        assert_refused(
            evaluate_preflight(&req, &all_granted(), &probe, None).unwrap(),
            "stale_observation",
        );
    }

    #[test]
    fn a_missing_permission_refuses_before_binding_and_validation() {
        let probe = FakeProbe::healthy();
        let mut req = click_request(Rung::Pixel);
        req.binding = None;
        let status = MacosPermissionStatus {
            post_event: false,
            ..all_granted()
        };
        let refusal = assert_refused(
            evaluate_preflight(&req, &status, &probe, None).unwrap(),
            "permission_missing",
        );
        assert!(refusal.recovery.contains("Post Event"), "{}", refusal.recovery);
        assert!(probe.validated.lock().unwrap().is_empty());
    }

    #[test]
    fn missing_accessibility_refuses_pixel_validation() {
        let probe = FakeProbe::healthy();
        let status = MacosPermissionStatus {
            accessibility: false,
            ..all_granted()
        };
        let refusal = assert_refused(
            evaluate_preflight(&click_request(Rung::Pixel), &status, &probe, None).unwrap(),
            "permission_missing",
        );
        assert!(refusal.recovery.contains("Accessibility"), "{}", refusal.recovery);
        assert!(probe.validated.lock().unwrap().is_empty());
    }

    #[test]
    fn focus_moving_to_another_app_is_refused_with_current_app() {
        let probe = FakeProbe::healthy();
        *probe.focused.lock().unwrap() = Some(FocusedApp {
            pid: Some(200),
            name: Some("Safari".to_string()),
            window_number: Some(77),
        });
        let refusal = assert_refused(
            evaluate_preflight(&click_request(Rung::Pixel), &all_granted(), &probe, None).unwrap(),
            "focus_changed",
        );
        assert_eq!(refusal.current_app.as_deref(), Some("Safari"));
        assert!(refusal.recovery.contains("Safari"));
        assert!(probe.validated.lock().unwrap().is_empty());
    }

    #[test]
    fn background_delivery_does_not_require_frontmost_focus() {
        let probe = FakeProbe::healthy();
        *probe.focused.lock().unwrap() = Some(FocusedApp {
            pid: Some(200),
            name: Some("Safari".to_string()),
            window_number: Some(77),
        });
        let mut req = click_request(Rung::AxAction);
        req.delivery = DeliveryMode::Background;
        evaluate_preflight(&req, &all_granted(), &probe, None).unwrap();
    }

    #[test]
    fn display_scale_or_bounds_change_is_refused_as_geometry_changed() {
        let probe = FakeProbe::healthy();
        *probe.geometry.lock().unwrap() = Some(DisplaySnapshot {
            display_id: 1,
            bounds: Rect::new(0, 0, 1440, 900),
            pixel_width: 3840,
            pixel_height: 2400,
        });
        let verdict =
            evaluate_preflight(&click_request(Rung::Pixel), &all_granted(), &probe, None).unwrap();
        assert_refused(verdict, "geometry_changed");

        let probe = FakeProbe::healthy();
        *probe.geometry.lock().unwrap() = None;
        let verdict =
            evaluate_preflight(&click_request(Rung::Pixel), &all_granted(), &probe, None).unwrap();
        assert_refused(verdict, "geometry_changed");
    }

    #[test]
    fn an_unknown_coordinate_mapping_refuses_pixel_actions() {
        let probe = FakeProbe::healthy();
        let mut req = click_request(Rung::Pixel);
        if let Some(binding) = req.binding.as_mut() {
            binding.coordinate_space_known = false;
        }
        let refusal = assert_refused(
            evaluate_preflight(&req, &all_granted(), &probe, None).unwrap(),
            "geometry_changed",
        );
        assert!(refusal.recovery.contains("coordinate mapping"));
    }

    #[test]
    fn a_dialog_at_the_pixel_point_is_refused_as_occluded_with_evidence() {
        let probe = FakeProbe::healthy();
        *probe.hit.lock().unwrap() = Some(ax::AxPointElement {
            role: "AXSheet".to_string(),
            label: Some("Replace?".to_string()),
            bounds: Some(Rect::new(150, 100, 300, 200)),
            pid: Some(100),
            app_name: Some("Notes".to_string()),
        });
        let refusal = assert_refused(
            evaluate_preflight(&click_request(Rung::Pixel), &all_granted(), &probe, None).unwrap(),
            "occluded",
        );
        let occluder = refusal.occluder.expect("an occluder");
        assert_eq!(occluder.role, "AXSheet");
        assert_eq!(occluder.label.as_deref(), Some("Replace?"));
        assert_eq!(occluder.bounds, Some(Rect::new(150, 100, 300, 200)));
    }

    #[test]
    fn a_different_window_on_top_is_refused_as_occluded() {
        let probe = FakeProbe::healthy();
        *probe.windows.lock().unwrap() = vec![WindowAtPoint {
            window_number: 99,
            owner_pid: Some(300),
            owner_name: Some("NotificationCenter".to_string()),
            bounds: Some(Rect::new(100, 80, 400, 200)),
            layer: 0,
        }];
        let refusal = assert_refused(
            evaluate_preflight(&click_request(Rung::Pixel), &all_granted(), &probe, None).unwrap(),
            "occluded",
        );
        let occluder = refusal.occluder.expect("an occluder");
        assert_eq!(occluder.role, "CGWindow");
        assert_eq!(occluder.label.as_deref(), Some("NotificationCenter"));
        assert_eq!(refusal.current_app.as_deref(), Some("NotificationCenter"));
    }

    #[test]
    fn a_stale_semantic_target_is_refused_without_fuzzy_relocation() {
        let probe = FakeProbe::healthy();
        *probe.validation_error.lock().unwrap() = Some(ax::AxError::StaleElement);
        let refusal = assert_refused(
            evaluate_preflight(&click_request(Rung::AxAction), &all_granted(), &probe, None)
                .unwrap(),
            "target_missing",
        );
        assert!(refusal.recovery.contains("no fuzzy relocation"));
        assert_eq!(probe.validated.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_target_from_an_older_tree_snapshot_is_refused() {
        let probe = FakeProbe::healthy();
        let mut req = click_request(Rung::AxAction);
        if let Some(binding) = req.binding.as_mut() {
            binding.snapshot_id = Some(9);
        }
        assert_refused(
            evaluate_preflight(&req, &all_granted(), &probe, None).unwrap(),
            "target_missing",
        );
        assert!(probe.validated.lock().unwrap().is_empty());
    }

    #[test]
    fn read_only_actions_pass_through_without_a_binding() {
        let probe = FakeProbe::healthy();
        for action in [
            DesktopAction::Screenshot { region: None },
            DesktopAction::ReadUiTree { app: None },
            DesktopAction::ListWindows,
            DesktopAction::Wait { milliseconds: 1 },
            DesktopAction::ClipboardGet,
        ] {
            let req = PreflightRequest {
                action,
                target: None,
                binding: None,
                expected_epoch: 0,
                current_epoch: Some(9),
                delivery: DeliveryMode::Foreground,
                rung: Some(Rung::Pixel),
            };
            assert_eq!(
                evaluate_preflight(&req, &all_granted(), &probe, None).unwrap(),
                PreflightVerdict::Proceed
            );
        }
    }

    #[test]
    fn a_target_outside_the_observed_display_is_refused() {
        let probe = FakeProbe::healthy();
        let mut req = click_request(Rung::Pixel);
        if let Some(target) = req.target.as_mut() {
            target.point = Some(Point::new(5000, 5000));
        }
        assert_refused(
            evaluate_preflight(&req, &all_granted(), &probe, None).unwrap(),
            "geometry_changed",
        );
    }

    #[test]
    fn preflight_errors_are_not_swallowed_as_proceed() {
        let probe = FakeProbe::healthy();
        *probe.focused_error.lock().unwrap() = Some("AX tree unavailable".to_string());
        let error = evaluate_preflight(&click_request(Rung::Pixel), &all_granted(), &probe, None)
            .unwrap_err();
        assert!(matches!(error, ComputerError::Other(_)), "{error:?}");
    }

    /// Live qualification against the real desktop.
    ///
    /// It takes one screenshot to obtain a real observation binding and runs
    /// preflight requests read-only: fresh pixel, stale epoch, changed focus,
    /// changed geometry and a pixel hit-test. It never dispatches a click and
    /// loudly reports a skip when permissions, a display, an interactive
    /// window or the capture itself are unavailable. Real TCC revocation and
    /// dialog occlusion remain manual checks documented in
    /// `docs/modules/computer.md`.
    #[tokio::test]
    async fn live_macos_preflight_qualification() {
        use crate::backend::NativePlatformBackend;
        use crate::platform_macos::{permissions, MacosComputerAdapter};
        use crate::MouseButton;
        use std::sync::Arc;

        let status = permissions::permission_status();
        eprintln!("[LIVE PREFLIGHT] probe permission_status={status:?} json={}", status.to_json());
        if !status.accessibility || !status.screen_recording || !status.post_event {
            let missing: Vec<&str> = status
                .missing()
                .iter()
                .map(|kind| kind.settings_pane())
                .collect();
            eprintln!(
                "[LIVE SKIP] live_macos_preflight_qualification skipped: Accessibility, Screen \
                 Recording and Post Event access must be granted ({missing:?}). Grant them in \
                 System Settings → Privacy & Security (Accessibility, Screen Recording), then \
                 restart the host and re-run; status={status:?}"
            );
            return;
        }
        let geometry = match capture::display_geometry_snapshot(None) {
            Ok(geometry) => geometry,
            Err(error) => {
                eprintln!(
                    "[LIVE SKIP] live_macos_preflight_qualification skipped: no usable display \
                     ({error}); permission status={status:?}"
                );
                return;
            }
        };
        let probe = NativePreflightProbe;
        let focused = match probe.focused_app() {
            Ok(Some(app)) => app,
            Ok(None) => {
                eprintln!(
                    "[LIVE SKIP] live_macos_preflight_qualification skipped: no frontmost \
                     application with an interactive window; permission status={status:?}"
                );
                return;
            }
            Err(error) => {
                eprintln!(
                    "[LIVE SKIP] live_macos_preflight_qualification skipped: focused app probe \
                     failed in this environment ({error}); permission status={status:?}"
                );
                return;
            }
        };
        let adapter =
            MacosComputerAdapter::new(Arc::new(NativePlatformBackend::new(std::env::temp_dir())));
        let capture_started = std::time::Instant::now();
        let screenshot = match adapter.screenshot(None).await {
            Ok(screenshot) => screenshot,
            Err(error) => {
                eprintln!(
                    "[LIVE SKIP] live_macos_preflight_qualification skipped: screen capture \
                     failed in this environment ({error}); permission status={status:?}"
                );
                return;
            }
        };
        let capture_ms = capture_started.elapsed().as_millis();
        let Some(binding) = adapter.observation_binding().await else {
            panic!("screenshot succeeded but the adapter published no observation binding");
        };
        let backend = binding.backend.as_deref().unwrap_or("unknown");
        let scale = geometry.pixel_width as f64 / f64::from(geometry.bounds.width.max(1));
        println!(
            "[LIVE PREFLIGHT] backend={backend} duration_ms={capture_ms} permission={status:?} \
             display={} points={}x{} pixels={}x{} scale={scale:.3} screenshot={}x{} \
             binding_seq={} backend={:?} pixel_dims={:?}x{:?}",
            geometry.display_id,
            geometry.bounds.width,
            geometry.bounds.height,
            geometry.pixel_width,
            geometry.pixel_height,
            screenshot.width,
            screenshot.height,
            binding.observation_seq,
            binding.backend,
            binding.display_pixel_width,
            binding.display_pixel_height,
        );
        assert!(screenshot.width > 0 && screenshot.height > 0);
        assert_eq!(binding.display_id, Some(geometry.display_id));
        assert_eq!(binding.display_bounds, Some(geometry.bounds));
        assert_eq!(binding.display_pixel_width, Some(geometry.pixel_width));
        assert_eq!(binding.display_pixel_height, Some(geometry.pixel_height));
        assert!(binding.coordinate_space_known);

        let center = Point::new(
            geometry.bounds.x + geometry.bounds.width as i32 / 2,
            geometry.bounds.y + geometry.bounds.height as i32 / 2,
        );
        let mut normalized = binding.clone();
        if focused.pid.is_some() || focused.name.is_some() {
            normalized.app_pid = focused.pid;
            normalized.app_name = focused.name.clone();
            normalized.window_number = focused.window_number;
        }
        let base_request = PreflightRequest {
            action: DesktopAction::PointerMove { to: center },
            target: None,
            binding: Some(normalized.clone()),
            expected_epoch: 0,
            current_epoch: Some(0),
            delivery: DeliveryMode::Foreground,
            rung: None,
        };
        let started = std::time::Instant::now();
        let fresh = adapter
            .preflight(&base_request)
            .await
            .expect("preflight must answer while permissions are granted");
        println!(
            "[LIVE PREFLIGHT] backend={backend} fresh duration_ms={} verdict={fresh:?}",
            started.elapsed().as_millis()
        );
        if let PreflightVerdict::Refused(refusal) = &fresh {
            assert!(
                matches!(
                    refusal.code.as_str(),
                    "focus_changed" | "geometry_changed" | "occluded" | "target_missing"
                ),
                "fresh preflight refused for an unexpected reason: {refusal:?}"
            );
        }

        // Legacy bindings must still go through the same epoch enforcement.
        let mut legacy_stale = normalized.clone();
        legacy_stale.backend = Some("legacy".to_string());
        let stale = PreflightRequest {
            expected_epoch: 0,
            current_epoch: Some(1),
            binding: Some(legacy_stale),
            ..base_request.clone()
        };
        let stale_refusal = expect_live_refusal(&adapter, &stale, "legacy stale").await;
        assert_eq!(stale_refusal.code, "stale_observation");
        println!(
            "[LIVE PREFLIGHT] backend=legacy stale verdict=refused code={} recovery={}",
            stale_refusal.code, stale_refusal.recovery
        );

        let mut wrong_focus = normalized.clone();
        wrong_focus.app_pid = Some(-999_999);
        wrong_focus.app_name = Some("Syscity No Such App".to_string());
        let focus_request = PreflightRequest {
            binding: Some(wrong_focus),
            ..base_request.clone()
        };
        let focus_refusal = expect_live_refusal(&adapter, &focus_request, "focus changed").await;
        assert_eq!(focus_refusal.code, "focus_changed");
        println!(
            "[LIVE PREFLIGHT] backend={backend} focus verdict=refused code={} \
             current_app={:?} recovery={}",
            focus_refusal.code, focus_refusal.current_app, focus_refusal.recovery
        );

        if focused.pid.is_some() || focused.name.is_some() {
            let mut wrong_geometry = normalized.clone();
            wrong_geometry.display_bounds = Some(Rect::new(
                geometry.bounds.x + 1,
                geometry.bounds.y,
                geometry.bounds.width,
                geometry.bounds.height,
            ));
            let geometry_request = PreflightRequest {
                binding: Some(wrong_geometry),
                ..base_request.clone()
            };
            let geometry_refusal =
                expect_live_refusal(&adapter, &geometry_request, "geometry changed").await;
            assert_eq!(geometry_refusal.code, "geometry_changed");
            println!(
                "[LIVE PREFLIGHT] backend={backend} geometry verdict=refused code={} \
                 recovery={}",
                geometry_refusal.code, geometry_refusal.recovery
            );
        }

        let pixel_request = PreflightRequest {
            action: DesktopAction::Click {
                target: ClickTarget::Coordinate(center),
                button: MouseButton::Left,
            },
            target: Some(ActionTarget {
                point: Some(center),
                element: None,
                app: normalized.app_name.clone(),
                snapshot: None,
            }),
            binding: Some(normalized),
            expected_epoch: 0,
            current_epoch: Some(0),
            delivery: DeliveryMode::Foreground,
            rung: Some(Rung::Pixel),
        };
        let pixel_started = std::time::Instant::now();
        let pixel = adapter
            .preflight(&pixel_request)
            .await
            .expect("pixel preflight must answer while permissions are granted");
        println!(
            "[LIVE PREFLIGHT] backend={backend} pixel point=({},{}) duration_ms={} \
             verdict={pixel:?}",
            center.x,
            center.y,
            pixel_started.elapsed().as_millis()
        );
        if let PreflightVerdict::Refused(refusal) = &pixel {
            assert_ne!(refusal.code, "permission_missing");
            assert_ne!(refusal.code, "stale_observation");
        }
    }

    async fn expect_live_refusal(
        adapter: &crate::platform_macos::MacosComputerAdapter,
        request: &PreflightRequest,
        label: &str,
    ) -> PreflightRefusal {
        match adapter
            .preflight(request)
            .await
            .expect("preflight must answer while permissions are granted")
        {
            PreflightVerdict::Refused(refusal) => refusal,
            PreflightVerdict::Proceed => panic!("{label} is expected to be refused"),
        }
    }
}
