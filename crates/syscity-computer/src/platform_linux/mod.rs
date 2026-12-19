//! Linux Computer adapter — wraps X11, Wayland, or headless tools.
//!
//! The native foundation (preflight, X11 input planning, capture, Wayland
//! capabilities and the persistent AT-SPI worker client) is unconditional so
//! its pure logic and fake-backed tests compile and run on every host. Only
//! the code that actually talks to an X server, AT-SPI bus or Wayland
//! compositor sits behind `cfg(target_os = "linux")`.

pub mod atspi;
pub mod atspi_worker;
pub mod preflight;
pub mod wayland;
pub mod x11_capture;
pub mod x11_input;
pub mod x11_native;

use std::sync::Arc;
use std::time::Duration;

use crate::backend::{PlatformBackend, PlatformTool};
use crate::element_index::{ActionTarget, SnapshotCache};
use crate::platform_linux::preflight::{
    evaluate_preflight, native_preflight_enforced, PreflightFacts, PreflightRefusal,
    PreflightRequest, PreflightVerdict, SharedObservationTracker, PROTECTED_CONTROL,
    PROVIDER_UNAVAILABLE, TEXT_UNMAPPABLE,
};
use crate::platform_linux::x11_input::{InputError, InputOutcome, NativeInputBackend};
use crate::platform_linux::x11_native::{LinuxNativeBackend, BACKEND_X11_NATIVE};
use crate::platform_tools::target_lock::{TargetLease, TargetLocks, DESKTOP};
use crate::{
    ActionEffect, ActionEvidence, ActionResult, AxAction, CleanupReport, ClickTarget,
    ComputerAdapter, ComputerError, DeliveryDisposition, DesktopAction, HitTestResult, MouseButton,
    Point, Rect, Result, RetryDisposition, Rung, Screenshot, UiElement, WaitCondition,
};

// ── X11 Adapter ─────────────────────────────────────────────────────────────

/// A native input gesture planned from a desktop action.
#[derive(Debug, Clone)]
enum NativeInputOp {
    Move {
        x: i32,
        y: i32,
    },
    Click {
        x: i32,
        y: i32,
        button: MouseButton,
        count: u32,
    },
    Drag {
        from: Point,
        to: Point,
    },
    Scroll {
        x: i32,
        y: i32,
        direction: crate::ScrollDirection,
        amount: i32,
    },
    Type {
        text: String,
    },
    Key {
        keys: Vec<String>,
    },
}

fn run_native_input(
    input: &NativeInputBackend,
    op: NativeInputOp,
) -> std::result::Result<InputOutcome, InputError> {
    match op {
        NativeInputOp::Move { x, y } => input.move_pointer(x, y),
        NativeInputOp::Click { x, y, button, count } => input.click(x, y, button, count),
        NativeInputOp::Drag { from, to } => input.drag(from, to),
        NativeInputOp::Scroll { x, y, direction, amount } => input.scroll(x, y, direction, amount),
        NativeInputOp::Type { text } => input.type_text(&text),
        NativeInputOp::Key { keys } => input.key_press(&keys),
    }
}

fn cleanup_json(
    cleanup: &Option<std::result::Result<CleanupReport, InputError>>,
) -> serde_json::Value {
    match cleanup {
        Some(Ok(report)) => serde_json::json!({
            "attempted": true,
            "ok": true,
            "owner": report.owner,
            "verified": report.verified,
            "remaining": report.remaining,
            "buttons_released": report.buttons_released,
            "keys_released": report.keys_released,
            "modifiers_released": report.modifiers_released,
            "error": report.error,
        }),
        Some(Err(error)) => serde_json::json!({
            "attempted": true,
            "ok": false,
            "error": error.to_string(),
        }),
        None => serde_json::json!({ "attempted": false }),
    }
}

pub struct X11ComputerAdapter {
    backend: Arc<dyn PlatformBackend>,
    /// Trees handed to callers, so an element id can be resolved back to the
    /// element it named. See [`crate::element_index`].
    snapshots: SnapshotCache,
    /// Native X11 observation and input. Unavailable on non-Linux hosts so the
    /// legacy tool path stays reachable; on Linux this is the default.
    ///
    /// Shared process-wide when constructed from the environment so the X11
    /// desktop-control tool and this adapter observe one connection and one
    /// held-input ledger.
    native: Arc<LinuxNativeBackend>,
    /// Shared observation sequence, mutation epoch and held-input state.
    tracker: SharedObservationTracker,
}

impl X11ComputerAdapter {
    pub fn new(backend: Arc<dyn PlatformBackend>) -> Self {
        Self::with_native(
            backend,
            LinuxNativeBackend::shared(),
            SharedObservationTracker::default(),
        )
    }

    pub fn with_native(
        backend: Arc<dyn PlatformBackend>,
        native: impl Into<Arc<LinuxNativeBackend>>,
        tracker: SharedObservationTracker,
    ) -> Self {
        Self {
            backend,
            snapshots: SnapshotCache::new(8),
            native: native.into(),
            tracker,
        }
    }

    /// Native observation, mutation and input tracker shared with sessions.
    pub fn tracker(&self) -> SharedObservationTracker {
        Arc::clone(&self.tracker)
    }

    /// Native backend diagnostics (used by tests and preflight refusal data).
    pub fn native_diagnostics(&self) -> serde_json::Value {
        let d = self.native.diagnostics();
        serde_json::json!({
            "backend": d.backend,
            "connected": d.connected,
            "randr": d.randr,
            "xfixes": d.xfixes,
            "xtest": d.xtest,
            "ewmh": d.ewmh,
            "input_ready": d.input_ready,
            "session_generation": d.session_generation,
            "error": d.error,
        })
    }

    fn native_ready(&self) -> bool {
        crate::platform_linux::x11_capture::native_x11_enabled() && self.native.is_available()
    }

    /// Whether the native X11 observation/capture backend connected.
    pub fn native_is_available(&self) -> bool {
        self.native.is_available()
    }

    /// Native display geometry from the X11/RandR snapshot, when available.
    pub fn native_display_geometry(&self) -> Option<crate::display::DisplayGeometry> {
        if !self.native_ready() {
            return None;
        }
        self.native
            .display_geometry()
            .ok()
            .filter(|geometry| !geometry.is_empty())
    }

    async fn acquire_desktop_lease(&self) -> TargetLease {
        let owner =
            format!("linux-x11:{}:{}", std::process::id(), self.native.session_generation());
        TargetLocks::global()
            .lock_across_processes(DESKTOP)
            .await
            .with_meta(owner, self.native.session_generation(), self.tracker.epoch())
    }

    fn retain_cleanup_lease(&self, lease: Option<TargetLease>) {
        if let Some(lease) = lease {
            let replaced = TargetLocks::global().retain_lease(lease);
            if replaced.is_some() {
                tracing::warn!(
                    "a retained desktop lease was replaced while cleanup was still pending; \
                     the previous lease is released"
                );
            }
        }
    }

    fn has_retained_cleanup_lease(&self) -> bool {
        TargetLocks::global().has_retained_lease(DESKTOP)
    }

    async fn take_or_acquire_cleanup_lease(&self) -> Option<TargetLease> {
        if let Some(lease) = TargetLocks::global().take_retained_lease(DESKTOP) {
            return Some(lease);
        }
        if !self.native_ready() {
            return None;
        }
        Some(self.acquire_desktop_lease().await)
    }

    fn native_refusal(
        &self,
        code: &str,
        reason: &str,
        recovery: &str,
        cleanup: &Option<std::result::Result<CleanupReport, InputError>>,
    ) -> ActionResult {
        let evidence = ActionEvidence::new(Rung::Pixel, ActionEffect::Refused)
            .with_delivery(DeliveryDisposition::NotDelivered)
            .with_retry(RetryDisposition::Safe)
            .with_recovery(recovery.to_string())
            .with_checkpoint_state(
                None,
                Some(self.tracker.epoch()),
                Some(BACKEND_X11_NATIVE.to_string()),
                (!self.input_ready())
                    .then(|| "pending input cleanup (input_ready=false)".to_string()),
                None,
            );
        ActionResult::error(format!("refused: {reason}"))
            .with_data(serde_json::json!({
                "refusal_code": code,
                "reason": reason,
                "recovery": recovery,
                "backend": BACKEND_X11_NATIVE,
                "cleanup": cleanup_json(cleanup),
                "diagnostics": self.native_diagnostics(),
            }))
            .with_evidence(evidence)
    }

    fn native_input_failure(
        &self,
        error: InputError,
        cleanup: Option<std::result::Result<CleanupReport, InputError>>,
    ) -> ActionResult {
        let reason = error.to_string();
        match &error {
            InputError::Unavailable(_) => self.native_refusal(
                PROVIDER_UNAVAILABLE,
                &reason,
                "restore the X11 XTEST connection and retry after re-observing",
                &cleanup,
            ),
            InputError::NotReady(_) => self.native_refusal(
                "input_not_ready",
                &reason,
                "release held input with cleanup_input, re-observe the screen, then retry",
                &cleanup,
            ),
            InputError::Text(_) => self.native_refusal(
                TEXT_UNMAPPABLE,
                &reason,
                "the current X11 keymap cannot produce this text; change the text or keymap and re-observe",
                &cleanup,
            ),
            InputError::InvalidScroll(_) => self.native_refusal(
                "invalid_input",
                &reason,
                "correct the scroll amount to 1..=4999 and retry",
                &cleanup,
            ),
            InputError::OwnerMismatch { .. } => self.native_refusal(
                "input_not_ready",
                &reason,
                "cleanup must run bound to the original held-input owner",
                &cleanup,
            ),
            InputError::Partial { sent, uncertain, .. } => {
                let delivery = if *uncertain {
                    DeliveryDisposition::DeliveryUncertain
                } else {
                    DeliveryDisposition::DeliveredUnverified
                };
                let evidence = ActionEvidence::new(Rung::Pixel, ActionEffect::Partial)
                    .with_delivery(delivery)
                    .with_retry(RetryDisposition::Unsafe)
                    .with_recovery(
                        "input failed after dispatch; inspect the screen and run cleanup before retrying",
                    )
                    .with_checkpoint_state(
                        None,
                        Some(self.tracker.epoch()),
                        Some(BACKEND_X11_NATIVE.to_string()),
                        (!self.input_ready())
                            .then(|| "pending input cleanup (input_ready=false)".to_string()),
                        None,
                    );
                ActionResult::error(format!("native X11 input uncertain: {reason}"))
                    .with_data(serde_json::json!({
                        "backend": BACKEND_X11_NATIVE,
                        "accepted_prefix": { "events_sent": sent, "uncertain": uncertain },
                        "remaining": "not_run",
                        "error": reason,
                        "cleanup": cleanup_json(&cleanup),
                        "diagnostics": self.native_diagnostics(),
                    }))
                    .with_evidence(evidence)
            }
            InputError::CleanupFailed { .. } => {
                let evidence = ActionEvidence::new(Rung::Pixel, ActionEffect::Partial)
                    .with_delivery(DeliveryDisposition::DeliveryUncertain)
                    .with_retry(RetryDisposition::Unsafe)
                    .with_recovery(
                        "cleanup failed; input remains unavailable until cleanup succeeds; inspect the screen",
                    )
                    .with_checkpoint_state(
                        None,
                        Some(self.tracker.epoch()),
                        Some(BACKEND_X11_NATIVE.to_string()),
                        Some("pending input cleanup (input_ready=false)".to_string()),
                        None,
                    );
                ActionResult::error(format!("native X11 input cleanup failed: {reason}"))
                    .with_data(serde_json::json!({
                        "backend": BACKEND_X11_NATIVE,
                        "accepted_prefix": { "events_sent": 0, "uncertain": true },
                        "remaining": "not_run",
                        "error": reason,
                        "cleanup": cleanup_json(&cleanup),
                        "diagnostics": self.native_diagnostics(),
                    }))
                    .with_evidence(evidence)
            }
        }
    }

    /// Dispatch an input gesture through the shared native XTest backend.
    ///
    /// Returns `None` for actions the native path does not handle so the
    /// legacy tool path stays available. Refusals and failures come back as
    /// `Ok(ActionResult)` with structured evidence; no legacy fallback happens
    /// after a native refusal (a pending key/button must not be retried by a
    /// second input path).
    async fn try_native_input(&self, action: &DesktopAction) -> Option<Result<ActionResult>> {
        if !self.native_ready() {
            return None;
        }
        let Some(input) = self.native.input() else {
            let reason = self
                .native
                .input_error()
                .unwrap_or_else(|| "native XTest input unavailable".to_string());
            return Some(Ok(self.native_refusal(
                PROVIDER_UNAVAILABLE,
                &reason,
                "restore XTEST support in the X server and retry after re-observing",
                &None,
            )));
        };
        let op = match action {
            DesktopAction::Click { target, button } => {
                let (x, y) = match self.resolve_click_point(target.clone()).await {
                    Ok(point) => point,
                    Err(e) => return Some(Err(e)),
                };
                let raw = self.native.desktop_to_raw(Point::new(x, y));
                NativeInputOp::Click {
                    x: raw.x,
                    y: raw.y,
                    button: *button,
                    count: 1,
                }
            }
            DesktopAction::DoubleClick { target, button } => {
                let (x, y) = match self.resolve_click_point(target.clone()).await {
                    Ok(point) => point,
                    Err(e) => return Some(Err(e)),
                };
                let raw = self.native.desktop_to_raw(Point::new(x, y));
                NativeInputOp::Click {
                    x: raw.x,
                    y: raw.y,
                    button: *button,
                    count: 2,
                }
            }
            DesktopAction::Scroll { target, direction, amount } => {
                let (x, y) = match self.resolve_click_point(target.clone()).await {
                    Ok(point) => point,
                    Err(e) => return Some(Err(e)),
                };
                let raw = self.native.desktop_to_raw(Point::new(x, y));
                NativeInputOp::Scroll {
                    x: raw.x,
                    y: raw.y,
                    direction: *direction,
                    amount: *amount,
                }
            }
            DesktopAction::Drag { from, to } => {
                let (from_x, from_y) = match self.resolve_click_point(from.clone()).await {
                    Ok(point) => point,
                    Err(e) => return Some(Err(e)),
                };
                let (to_x, to_y) = match self.resolve_click_point(to.clone()).await {
                    Ok(point) => point,
                    Err(e) => return Some(Err(e)),
                };
                NativeInputOp::Drag {
                    from: self.native.desktop_to_raw(Point::new(from_x, from_y)),
                    to: self.native.desktop_to_raw(Point::new(to_x, to_y)),
                }
            }
            DesktopAction::Hover { target } => {
                let (x, y) = match self.resolve_click_point(target.clone()).await {
                    Ok(point) => point,
                    Err(e) => return Some(Err(e)),
                };
                let raw = self.native.desktop_to_raw(Point::new(x, y));
                NativeInputOp::Move { x: raw.x, y: raw.y }
            }
            DesktopAction::PointerMove { to } => {
                let raw = self.native.desktop_to_raw(*to);
                NativeInputOp::Move { x: raw.x, y: raw.y }
            }
            DesktopAction::Type { text, .. } => NativeInputOp::Type { text: text.clone() },
            DesktopAction::KeyPress { keys } => NativeInputOp::Key { keys: keys.clone() },
            _ => return None,
        };

        let message_point = match &op {
            NativeInputOp::Move { x, y } => Some((x, y)),
            NativeInputOp::Click { x, y, .. } => Some((x, y)),
            NativeInputOp::Scroll { x, y, .. } => Some((x, y)),
            _ => None,
        };
        if !self.input_ready() || self.has_retained_cleanup_lease() {
            let reason = self
                .tracker
                .pending_cleanup()
                .or_else(|| self.native.unavailable_reason())
                .unwrap_or_else(|| {
                    "native input is not ready (held input or pending cleanup)".to_string()
                });
            return Some(Ok(self.native_refusal(
                "input_not_ready",
                &reason,
                "release held input with cleanup_input, re-observe the screen, then retry",
                &None,
            )));
        }

        let lease = self.acquire_desktop_lease().await;
        let input_for_task = Arc::clone(&input);
        let op_for_task = op.clone();
        let (outcome, cleanup): (
            std::result::Result<InputOutcome, InputError>,
            Option<std::result::Result<CleanupReport, InputError>>,
        ) = match tokio::task::spawn_blocking(move || {
            let outcome = run_native_input(&input_for_task, op_for_task);
            let cleanup = if outcome.is_err() {
                Some(input_for_task.cleanup(input_for_task.owner()))
            } else {
                None
            };
            (outcome, cleanup)
        })
        .await
        {
            Ok(result) => result,
            Err(join_error) => {
                let input_for_cleanup = Arc::clone(&input);
                let cleanup = tokio::task::spawn_blocking(move || {
                    input_for_cleanup.cleanup(input_for_cleanup.owner())
                })
                .await
                .unwrap_or_else(|e| {
                    Err(InputError::Unavailable(format!("cleanup task failed: {e}")))
                });
                (
                    Err(InputError::Partial {
                        sent: 0,
                        message: format!("input task failed: {join_error}"),
                        uncertain: true,
                    }),
                    Some(cleanup),
                )
            }
        };

        let retain_lease = match &cleanup {
            Some(Ok(report)) if report.verified && report.remaining == 0 => {
                if self.tracker.confirm_cleanup().is_some() {
                    tracing::info!("native X11 input cleanup confirmed; input is ready again");
                }
                false
            }
            Some(Ok(report)) => {
                self.tracker.note_pending_cleanup(format!(
                    "X11 input cleanup incomplete: {} remaining, verified={}",
                    report.remaining, report.verified
                ));
                true
            }
            Some(Err(error)) => {
                self.tracker
                    .note_pending_cleanup(format!("X11 input cleanup failed: {error}"));
                true
            }
            None => false,
        };
        if retain_lease {
            self.retain_cleanup_lease(Some(lease));
        } else {
            drop(lease);
        }

        match outcome {
            Ok(outcome) => {
                let message = match (&op, message_point) {
                    (NativeInputOp::Click { count, .. }, Some((x, y))) if *count > 1 => {
                        format!("Double-clicked at {}, {}", x, y)
                    }
                    (NativeInputOp::Click { .. }, Some((x, y))) => {
                        format!("Clicked at {}, {}", x, y)
                    }
                    (NativeInputOp::Drag { .. }, _) => match &op {
                        NativeInputOp::Drag { from, to } => {
                            format!("Dragged from {},{} to {},{}", from.x, from.y, to.x, to.y)
                        }
                        _ => "Dragged".to_string(),
                    },
                    (NativeInputOp::Scroll { .. }, Some((x, y))) => match &op {
                        NativeInputOp::Scroll {
                            direction, amount, ..
                        } => format!("Scrolled {:?} {} times at {}, {}", direction, amount, x, y),
                        _ => "Scrolled".to_string(),
                    },
                    (NativeInputOp::Type { text }, _) => format!("Typed: {}", text),
                    (NativeInputOp::Key { keys }, _) => {
                        let key_str = keys
                            .iter()
                            .map(|k| crate::evdev_key_name(k))
                            .collect::<Vec<_>>()
                            .join("+");
                        format!("Pressed: {}", key_str)
                    }
                    (NativeInputOp::Move { .. }, Some((x, y))) => match action {
                        DesktopAction::Hover { .. } => "the pointer is now over the target; the next capture shows whether the control reacted".to_string(),
                        _ => format!("the pointer moved to ({}, {}); nothing was pressed", x, y),
                    },
                    _ => "native X11 input delivered".to_string(),
                };
                let evidence = ActionEvidence::new(Rung::Pixel, ActionEffect::Unverifiable)
                    .with_delivery(DeliveryDisposition::DeliveredUnverified)
                    .with_recovery("input was injected; re-observe the screen to verify the effect")
                    .with_checkpoint_state(
                        None,
                        Some(self.tracker.epoch()),
                        Some(BACKEND_X11_NATIVE.to_string()),
                        (!self.input_ready())
                            .then(|| "pending input cleanup (input_ready=false)".to_string()),
                        None,
                    );
                Some(Ok(ActionResult::success(message)
                    .with_data(serde_json::json!({
                        "backend": BACKEND_X11_NATIVE,
                        "outcome": outcome,
                        "cleanup": cleanup_json(&cleanup),
                        "diagnostics": self.native_diagnostics(),
                    }))
                    .with_evidence(evidence)))
            }
            Err(error) => Some(Ok(self.native_input_failure(error, cleanup))),
        }
    }

    /// Resolve a target and return only its coordinates.
    async fn resolve_click_point(&self, target: ClickTarget) -> Result<(i32, i32)> {
        let resolved = self.resolve_target(&target).await?;
        let point = resolved.coordinates()?;
        Ok((point.x, point.y))
    }
}

#[async_trait::async_trait]
impl ComputerAdapter for X11ComputerAdapter {
    async fn screenshot(&self, region: Option<Rect>) -> Result<Screenshot> {
        if self.native_ready() {
            match self.native.capture_screen(region, true) {
                Ok(screenshot) => {
                    self.native.binding(None, &self.tracker);
                    return Ok(screenshot);
                }
                Err(reason) => {
                    tracing::warn!(
                        reason = %reason,
                        "native X11 capture failed; falling back to legacy CLI capture"
                    );
                }
            }
        }
        let shot = crate::platform_common::screenshot_via_tool(
            self.backend.as_ref(),
            PlatformTool::X11Screenshot,
            region,
        )
        .await?;
        if self.native_ready() {
            self.native.binding(None, &self.tracker);
        }
        Ok(shot)
    }

    async fn read_ui_tree(&self, app: Option<&str>) -> Result<Vec<UiElement>> {
        if self.native_ready() && crate::platform_linux::atspi_worker::native_atspi_enabled() {
            let selector = self.native_root_selector(app)?;
            let requested_app = app.map(String::from);
            let tree = tokio::task::spawn_blocking(move || {
                let mut service = crate::platform_linux::atspi::shared_service();
                let limits = crate::platform_linux::atspi::TreeLimits {
                    max_depth: 3,
                    ..Default::default()
                };
                service
                    .read_tree(&selector, &limits)
                    .map_err(|e| e.to_string())
            })
            .await
            .map_err(|e| ComputerError::ToolFailed(format!("AT-SPI read task failed: {e}")))?
            .map_err(ComputerError::ToolFailed)?;
            let app_name =
                requested_app.or_else(|| tree.roots.first().and_then(|r| r.label.clone()));
            // Native semantic ids (`atspi:generation:slot:token`) are non-empty
            // and survive SnapshotCache::store, so an element id resolves back
            // to an exact look later.
            return Ok(self.snapshots.store(tree.roots, app_name).await.roots);
        }
        let args = if let Some(a) = app {
            serde_json::json!({ "app": a })
        } else {
            serde_json::json!({})
        };
        let data = crate::platform_common::accessibility_via_tool(
            self.backend.as_ref(),
            PlatformTool::X11Accessibility,
            args,
        )
        .await?;
        let elements = crate::parse_accessibility_elements(Some(&data));
        let app_name = data.get("app").and_then(|v| v.as_str()).map(String::from);
        // The returned ids are only resolvable because the tree is cached.
        Ok(self.snapshots.store(elements, app_name).await.roots)
    }

    async fn display_geometry(&self) -> Result<crate::display::DisplayGeometry> {
        if self.native_ready() {
            if let Ok(geometry) = self.native.display_geometry() {
                if !geometry.is_empty() {
                    return Ok(geometry);
                }
            }
        }
        Ok(crate::display::detect().await)
    }

    async fn observation_binding(&self) -> Option<crate::ObservationBinding> {
        if !self.native_ready() {
            return None;
        }
        Some(self.native.binding(None, &self.tracker))
    }

    fn mutation_epoch(&self) -> u64 {
        self.tracker.epoch()
    }

    async fn preflight(&self, request: &PreflightRequest) -> PreflightVerdict {
        if !crate::platform_linux::x11_capture::native_x11_enabled() {
            // The operator explicitly chose the legacy CLI path. It has no
            // native observation model to preflight against; keeping it
            // usable is the point of the switch, and every tool result it
            // produces is labelled `backend=legacy_cli`.
            tracing::warn!(
                diagnostics = ?self.native_diagnostics(),
                "SYSCITY_LINUX_NATIVE_X11=0: native preflight skipped for legacy CLI path"
            );
            return PreflightVerdict::Proceed;
        }
        let (facts, diagnostics) = if !self.native.is_available() {
            (
                PreflightFacts::unavailable(
                    self.native
                        .unavailable_reason()
                        .unwrap_or_else(|| "native X11 observation unavailable".to_string()),
                )
                .with_epoch(self.tracker.epoch()),
                self.native_diagnostics(),
            )
        } else {
            let observation = self.native.observe();
            let provider_ok = observation.error.is_none();
            let mut current = observation.binding(None);
            current.observation_seq = self.tracker.seq();
            let mut facts = observation.facts(
                Some(current),
                self.tracker.epoch(),
                provider_ok,
                observation.error.clone(),
            );
            let text = crate::platform_linux::preflight::text_to_validate(&request.action);
            if let Some(text) = text {
                facts.text_mappable = Some(self.native.text_mappable(text).unwrap_or(false));
            }
            (facts, self.native_diagnostics())
        };
        let verdict = evaluate_preflight(request, &facts);
        if !native_preflight_enforced() {
            if let Some(refusal) = verdict.refusal() {
                tracing::warn!(
                    code = %refusal.code,
                    recovery = %refusal.recovery,
                    ?diagnostics,
                    "native preflight refusal observed in diagnostics-only mode"
                );
            }
            return PreflightVerdict::Proceed;
        }
        verdict
    }

    fn input_ready(&self) -> bool {
        self.tracker.input_ready() && (!self.native_ready() || self.native.input_ready())
    }

    async fn cleanup_input(&self) -> Result<CleanupReport> {
        let lease = self.take_or_acquire_cleanup_lease().await;
        if self.native_ready() {
            match self.native.cleanup_input() {
                Ok(report) if report.verified && report.remaining == 0 => {
                    self.tracker.confirm_cleanup();
                    drop(lease);
                    return Ok(report);
                }
                Ok(report) => {
                    self.tracker.note_pending_cleanup(format!(
                        "X11 input cleanup incomplete: {} remaining, verified={}",
                        report.remaining, report.verified
                    ));
                    self.retain_cleanup_lease(lease);
                    return Ok(report);
                }
                Err(error) => {
                    let reason = error.to_string();
                    self.tracker.note_pending_cleanup(reason.clone());
                    self.retain_cleanup_lease(lease);
                    return Err(ComputerError::ToolFailed(format!(
                        "X11 input cleanup failed: {reason}"
                    )));
                }
            }
        }
        if let Some(reason) = self.tracker.pending_cleanup() {
            self.retain_cleanup_lease(lease);
            return Err(ComputerError::ToolFailed(format!(
                "legacy X11 input has no held-input ledger to clean up: {reason}"
            )));
        }
        drop(lease);
        Ok(CleanupReport {
            owner: "linux-x11-legacy-cli".to_string(),
            verified: true,
            ..CleanupReport::default()
        })
    }

    async fn hit_test(&self, point: Point, target: Option<&ActionTarget>) -> HitTestResult {
        if !self.native_ready() {
            return HitTestResult::Unknown;
        }
        self.native.hit_test(point, target)
    }

    async fn active_app(&self) -> Option<String> {
        if !self.native_ready() {
            return None;
        }
        self.native.active_app()
    }

    async fn application_at(&self, point: Point) -> Option<String> {
        if !self.native_ready() {
            return None;
        }
        self.native.application_at(point)
    }

    async fn perform_ax_action(
        &self,
        target: &ActionTarget,
        action: AxAction,
    ) -> Result<ActionResult> {
        let owner =
            format!("linux-x11-atspi:{}:{}", std::process::id(), self.native.session_generation());
        let result = perform_native_ax_action(
            target,
            action,
            &owner,
            self.native.session_generation(),
            self.tracker.epoch(),
        )
        .await;
        let refused = result
            .as_ref()
            .ok()
            .and_then(|r| r.evidence.as_ref())
            .is_some_and(|e| e.effect == ActionEffect::Refused);
        if !refused {
            self.tracker.bump_epoch();
        }
        result
    }

    async fn execute(&self, action: DesktopAction) -> Result<ActionResult> {
        let mutating = crate::screen_state::is_screen_mutating_action(&action)
            || matches!(
                action,
                DesktopAction::Hover { .. }
                    | DesktopAction::PointerMove { .. }
                    | DesktopAction::ClipboardSet { .. }
            );
        let result = async {
            if let Some(result) = self.try_native_input(&action).await {
                return result;
            }
            match action {
            DesktopAction::Screenshot { region } => {
                let ss = self.screenshot(region).await?;
                Ok(ActionResult::success("screenshot captured")
                    .with_data(serde_json::to_value(&ss).unwrap_or_default()))
            }
            DesktopAction::Click { target, button } => {
                let (x, y) = self.resolve_click_point(target).await?;
                let btn_num = match button {
                    MouseButton::Left => 1,
                    MouseButton::Middle => 2,
                    MouseButton::Right => 3,
                };
                let args = serde_json::json!({
                    "action": "click", "x": x, "y": y, "button": btn_num,
                });
                crate::platform_common::run_action_tool(
                    self.backend.as_ref(),
                    PlatformTool::X11DesktopControl,
                    args,
                    "desktop control not found",
                )
                .await
            }
            DesktopAction::DoubleClick { target, button } => {
                let (x, y) = self.resolve_click_point(target).await?;
                let btn_num = match button {
                    MouseButton::Left => 1,
                    MouseButton::Middle => 2,
                    MouseButton::Right => 3,
                };
                let args = serde_json::json!({
                    "action": "double_click", "x": x, "y": y, "button": btn_num,
                });
                crate::platform_common::run_action_tool(
                    self.backend.as_ref(),
                    PlatformTool::X11DesktopControl,
                    args,
                    "desktop control not found",
                )
                .await
            }
            DesktopAction::Scroll { target, direction, amount } => {
                let (x, y) = self.resolve_click_point(target).await?;
                let dir_str = match direction {
                    crate::ScrollDirection::Up => "up",
                    crate::ScrollDirection::Down => "down",
                    crate::ScrollDirection::Left => "left",
                    crate::ScrollDirection::Right => "right",
                };
                let args = serde_json::json!({
                    "action": "scroll", "x": x, "y": y, "direction": dir_str, "amount": amount,
                });
                crate::platform_common::run_action_tool(
                    self.backend.as_ref(),
                    PlatformTool::X11DesktopControl,
                    args,
                    "desktop control not found",
                )
                .await
            }
            DesktopAction::Drag { from, to } => {
                let (from_x, from_y) = self.resolve_click_point(from).await?;
                let (to_x, to_y) = self.resolve_click_point(to).await?;
                let args = serde_json::json!({
                    "action": "drag", "from_x": from_x, "from_y": from_y, "to_x": to_x, "to_y": to_y,
                });
                let result = self
                    .backend
                    .execute(PlatformTool::X11DesktopControl, args)
                    .await
                    .ok_or_else(|| {
                        ComputerError::ToolFailed("desktop control not found".to_string())
                    })?
                    .map_err(|e| ComputerError::ToolFailed(e.to_string()))?;
                // Read the release guard's flag *before* the success check: it
                // is set on a drag that failed after the button went down, so
                // `!result.success` is true there too and a bare failure would
                // drop the one fact the caller needs — that the button was
                // released, so a retry is safe rather than a pointer that may
                // still be held.
                let released = result
                    .data
                    .as_ref()
                    .and_then(|d| d.get("emergency_release_posted"))
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                if released {
                    let mut action_result =
                        ActionResult::error(result.error.unwrap_or_else(|| {
                            "the drag failed after pressing the button; it was released".to_string()
                        }));
                    action_result.data =
                        Some(serde_json::json!({ "emergency_release_posted": true }));
                    return Ok(action_result);
                }
                if !result.success {
                    // The tool ran; what it ran said it failed. Reducing that
                    // to `success` reports an action that did not happen as one
                    // that did — the whole point of the tool's own flag.
                    return Err(ComputerError::ToolFailed(result.error.unwrap_or_else(|| {
                        "the action reported failure without a reason".to_string()
                    })));
                }
                Ok(ActionResult::success(result.output))
            }
            DesktopAction::Hover { target } => {
                let (x, y) = self.resolve_click_point(target).await?;
                self.move_pointer(x, y, true).await
            }
            DesktopAction::PointerMove { to } => self.move_pointer(to.x, to.y, false).await,
            DesktopAction::CloseWindow { title_pattern } => {
                let args = serde_json::json!({
                    "action": "close_window", "name": title_pattern,
                });
                crate::platform_common::run_action_tool(
                    self.backend.as_ref(),
                    PlatformTool::X11DesktopControl,
                    args,
                    "desktop control not found",
                )
                .await
            }
            DesktopAction::Type { text, .. } => {
                let args = serde_json::json!({ "action": "type", "text": text });
                crate::platform_common::run_action_tool(
                    self.backend.as_ref(),
                    PlatformTool::X11DesktopControl,
                    args,
                    "desktop control not found",
                )
                .await
            }
            DesktopAction::KeyPress { keys } => {
                let args = serde_json::json!({ "action": "key", "keys": keys });
                crate::platform_common::run_action_tool(
                    self.backend.as_ref(),
                    PlatformTool::X11DesktopControl,
                    args,
                    "desktop control not found",
                )
                .await
            }
            DesktopAction::ClipboardGet => {
                let args = serde_json::json!({ "action": "get" });
                crate::platform_common::run_action_tool(
                    self.backend.as_ref(),
                    PlatformTool::X11Clipboard,
                    args,
                    "clipboard tool not found",
                )
                .await
            }
            DesktopAction::ClipboardSet { text } => {
                let args = serde_json::json!({ "action": "set", "text": text });
                crate::platform_common::run_action_tool(
                    self.backend.as_ref(),
                    PlatformTool::X11Clipboard,
                    args,
                    "clipboard tool not found",
                )
                .await
            }
            DesktopAction::LaunchApp { name, wait_for_ready, .. } => {
                let result = tokio::process::Command::new(&name).spawn().map_err(|e| {
                    ComputerError::ToolFailed(format!("Failed to launch {}: {}", name, e))
                })?;
                drop(result);
                if wait_for_ready {
                    let ready = self
                        .wait_for(
                            WaitCondition::ProcessRunning { name: name.clone() },
                            Duration::from_secs(10),
                        )
                        .await?;
                    if !ready {
                        return Ok(ActionResult::error(format!(
                            "Launched {} but it did not appear within 10s",
                            name
                        )));
                    }
                }
                Ok(ActionResult::success(format!("Launched {}", name)))
            }
            DesktopAction::ActivateWindow { title_pattern } => {
                let args = serde_json::json!({
                    "action": "activate_window",
                    "name": title_pattern,
                });
                crate::platform_common::run_action_tool(
                    self.backend.as_ref(),
                    PlatformTool::X11DesktopControl,
                    args,
                    "desktop control not found",
                )
                .await
            }
            DesktopAction::Wait { milliseconds } => {
                tokio::time::sleep(Duration::from_millis(milliseconds)).await;
                Ok(ActionResult::success(format!("Waited {}ms", milliseconds)))
            }
            DesktopAction::GetSystemStatus => {
                let status = tokio::task::spawn_blocking(|| {
                    let mut monitor = crate::system::SystemMonitor::new();
                    monitor.get_status()
                })
                .await
                .map_err(|e| ComputerError::Other(format!("System monitor failed: {}", e)))?;
                Ok(ActionResult::success("System status retrieved")
                    .with_data(serde_json::to_value(&status).unwrap_or_default()))
            }
            DesktopAction::ListProcesses { filter, limit } => {
                let procs = tokio::task::spawn_blocking(move || {
                    let mut monitor = crate::system::SystemMonitor::new();
                    monitor.list_processes(filter.as_deref(), limit)
                })
                .await
                .map_err(|e| ComputerError::Other(format!("Process list failed: {}", e)))?;
                Ok(ActionResult::success(format!("Found {} processes", procs.len()))
                    .with_data(serde_json::to_value(&procs).unwrap_or_default()))
            }
            DesktopAction::KillProcess { pid, name, force } => {
                let killed_pid = tokio::task::spawn_blocking(move || {
                    let mut monitor = crate::system::SystemMonitor::new();
                    monitor.kill_process(pid, name.as_deref(), force)
                })
                .await
                .map_err(|e| ComputerError::Other(format!("Kill failed: {}", e)))??;
                Ok(ActionResult::success(format!("Killed process {}", killed_pid)))
            }
            DesktopAction::RestartProcess { pid, name, force } => {
                let new_pid = tokio::task::spawn_blocking(move || {
                    let mut monitor = crate::system::SystemMonitor::new();
                    monitor.restart_process(pid, name.as_deref(), force)
                })
                .await
                .map_err(|e| ComputerError::Other(format!("Restart failed: {}", e)))??;
                Ok(ActionResult::success(format!("Process restarted, new PID: {}", new_pid)))
            }
            DesktopAction::SetProcessPriority { pid, name, priority } => {
                let updated_pid = tokio::task::spawn_blocking(move || {
                    let mut monitor = crate::system::SystemMonitor::new();
                    monitor.set_process_priority(pid, name.as_deref(), priority)
                })
                .await
                .map_err(|e| ComputerError::Other(format!("Priority change failed: {}", e)))??;
                Ok(ActionResult::success(format!("Priority set for PID {}", updated_pid)))
            }
            // ── Window management ──────────────────────────────────────────
            DesktopAction::ListWindows => {
                let args = serde_json::json!({ "action": "list_windows" });
                crate::platform_common::run_action_tool(
                    self.backend.as_ref(),
                    PlatformTool::X11DesktopControl,
                    args,
                    "desktop control not found",
                )
                .await
            }
            DesktopAction::GetWindowGeometry { title_pattern, .. } => {
                let args =
                    serde_json::json!({ "action": "get_window_geometry", "name": title_pattern });
                crate::platform_common::run_action_tool(
                    self.backend.as_ref(),
                    PlatformTool::X11DesktopControl,
                    args,
                    "desktop control not found",
                )
                .await
            }
            DesktopAction::MoveWindow { title_pattern, x, y } => {
                let args = serde_json::json!({ "action": "move_window", "name": title_pattern, "x": x, "y": y });
                crate::platform_common::run_action_tool(
                    self.backend.as_ref(),
                    PlatformTool::X11DesktopControl,
                    args,
                    "desktop control not found",
                )
                .await
            }
            DesktopAction::ResizeWindow { title_pattern, width, height } => {
                let args = serde_json::json!({ "action": "resize_window", "name": title_pattern, "width": width, "height": height });
                crate::platform_common::run_action_tool(
                    self.backend.as_ref(),
                    PlatformTool::X11DesktopControl,
                    args,
                    "desktop control not found",
                )
                .await
            }
            DesktopAction::MinimizeWindow { title_pattern } => {
                let args =
                    serde_json::json!({ "action": "minimize_window", "name": title_pattern });
                crate::platform_common::run_action_tool(
                    self.backend.as_ref(),
                    PlatformTool::X11DesktopControl,
                    args,
                    "desktop control not found",
                )
                .await
            }
            DesktopAction::MaximizeWindow { title_pattern } => {
                let args =
                    serde_json::json!({ "action": "maximize_window", "name": title_pattern });
                crate::platform_common::run_action_tool(
                    self.backend.as_ref(),
                    PlatformTool::X11DesktopControl,
                    args,
                    "desktop control not found",
                )
                .await
            }
            DesktopAction::ReadUiTree { app } => {
                let tree = self.read_ui_tree(app.as_deref()).await?;
                Ok(ActionResult::success(serde_json::to_string(&tree).unwrap_or_default()))
            }
        }
        }
        .await;
        let refused = matches!(
            &result,
            Ok(result)
                if result
                    .evidence
                    .as_ref()
                    .is_some_and(|e| e.effect == ActionEffect::Refused)
        );
        if mutating && !refused {
            // Any dispatch that may have reached the desktop invalidates
            // observations taken before it; the next action must re-observe.
            self.tracker.bump_epoch();
        }
        result
    }

    async fn wait_for(&self, condition: WaitCondition, timeout: Duration) -> Result<bool> {
        crate::platform_common::wait_for_condition(self, &condition, timeout).await
    }
}

impl X11ComputerAdapter {
    /// The desktop-control operation this backend uses.
    fn desktop_control_tool(&self) -> PlatformTool {
        PlatformTool::X11DesktopControl
    }

    /// Move the pointer to a point through the desktop-control tool.
    ///
    /// A hover and a bare move are the same gesture to the platform — one
    /// `mousemove` with no button — so they share one path and differ only in
    /// what the result claims. `hovered` is what decides the sentence: a
    /// hover says the next capture answers the question, a move says nothing
    /// was pressed and nothing is being asked.
    async fn move_pointer(&self, x: i32, y: i32, hovered: bool) -> Result<ActionResult> {
        // Both Linux backends' schemas name the action `move`.
        let args = serde_json::json!({ "action": "move", "x": x, "y": y });
        let tool = self.desktop_control_tool();
        let result = self
            .backend
            .execute(tool, args)
            .await
            .ok_or_else(|| ComputerError::ToolFailed("desktop control not found".to_string()))?
            .map_err(|e| ComputerError::ToolFailed(e.to_string()))?;
        if !result.success {
            return Err(ComputerError::ToolFailed(
                result
                    .error
                    .unwrap_or_else(|| "the pointer did not move".to_string()),
            ));
        }
        if hovered {
            Ok(ActionResult::success(
                "the pointer is now over the target; the next capture shows whether the \
                     control reacted",
            )
            .with_data(serde_json::json!({ "pointer": { "x": x, "y": y } })))
        } else {
            Ok(ActionResult::success(format!(
                "the pointer moved to ({x}, {y}); nothing was pressed"
            )))
        }
    }

    async fn resolve_target(&self, target: &ClickTarget) -> Result<ActionTarget> {
        crate::platform_common::resolve_snapshot_target(self, &self.snapshots, target).await
    }

    /// Build an exact AT-SPI root selector. A numeric `app` is a positive PID,
    /// any other string is an exact application name; with no `app`, bind to
    /// the genuinely active X11 window's PID and process generation.
    fn native_root_selector(
        &self,
        app: Option<&str>,
    ) -> Result<crate::platform_linux::atspi_worker::RootSelector> {
        let requested = app.map(str::trim).filter(|a| !a.is_empty());
        match requested {
            Some(value) => match value.parse::<i32>() {
                Ok(pid) if pid > 0 => {
                    let mut selector =
                        crate::platform_linux::atspi_worker::RootSelector::by_pid(pid);
                    selector.process_generation =
                        crate::platform_linux::x11_native::process_generation(pid);
                    Ok(selector)
                }
                _ => Ok(crate::platform_linux::atspi_worker::RootSelector {
                    app_name: Some(value.to_string()),
                    ..Default::default()
                }),
            },
            None => {
                // The adapter's own native backend: headless/Xvfb and fixed
                // display adapters bind to the same session generation and
                // observation they were built with, never a fresh local
                // `DISPLAY` connection.
                let observation = self.native.observe();
                let Some(pid) = observation.active_pid else {
                    return Err(ComputerError::ToolFailed(format!(
                        "no exact active root is available ({})",
                        observation
                            .error
                            .unwrap_or_else(|| "active window has no _NET_WM_PID".to_string())
                    )));
                };
                let mut selector = crate::platform_linux::atspi_worker::RootSelector::by_pid(pid);
                selector.process_generation = observation.process_generation;
                Ok(selector)
            }
        }
    }
}

/// Refusal result for a protected control. Evidence says `Refused` /
/// `NotDelivered` / retry `Safe`, and the caller must never fall through to
/// pixel/keyboard delivery for it.
fn protected_refusal(reason: impl Into<String>) -> ActionResult {
    let reason = reason.into();
    let evidence = ActionEvidence::new(Rung::AxAction, ActionEffect::Refused)
        .with_delivery(DeliveryDisposition::NotDelivered)
        .with_retry(RetryDisposition::Safe)
        .with_recovery(
            "do not read or modify a protected/sensitive control; ask the user to enter it",
        );
    ActionResult::error(format!("refused: {reason}"))
        .with_data(serde_json::json!({
            "refusal_code": PROTECTED_CONTROL,
            "reason": reason,
            "backend": "atspi_native",
        }))
        .with_evidence(evidence)
}

/// Refusal result for an invalid/stale/ambiguous semantic target. No
/// fallback to coordinates or XTest is safe because the requested element
/// identity was not established.
fn ax_refusal(reason: impl Into<String>, recovery: impl Into<String>) -> ActionResult {
    let reason = reason.into();
    let recovery = recovery.into();
    let evidence = ActionEvidence::new(Rung::AxAction, ActionEffect::Refused)
        .with_delivery(DeliveryDisposition::NotDelivered)
        .with_retry(RetryDisposition::Safe)
        .with_recovery(recovery.clone());
    ActionResult::error(format!("refused: {reason}"))
        .with_data(serde_json::json!({
            "refusal_code": "stale_observation",
            "reason": reason,
            "recovery": recovery,
            "backend": "atspi_native",
        }))
        .with_evidence(evidence)
}

async fn perform_native_ax_action(
    target: &ActionTarget,
    action: AxAction,
    owner: &str,
    session_generation: u64,
    mutation_epoch: u64,
) -> Result<ActionResult> {
    if !crate::platform_linux::atspi_worker::native_atspi_enabled() {
        return Err(ComputerError::UnsupportedPlatform(
            "native AT-SPI actions are disabled by SYSCITY_LINUX_NATIVE_ATSPI=0".to_string(),
        ));
    }

    // Protected targets are refused before a look is even created.
    if let Some(element) = &target.element {
        if element.protected {
            return Ok(protected_refusal(
                "the target element is marked as a protected/sensitive control",
            ));
        }
    }
    let Some(element) = &target.element else {
        return Err(ComputerError::UnsupportedPlatform(
            "an accessibility action needs a resolved element".to_string(),
        ));
    };
    let Some((_generation, _slot, token)) =
        crate::platform_linux::atspi::parse_element_id(&element.id)
    else {
        return Err(ComputerError::UnsupportedPlatform(format!(
            "element id '{}' is not a native AT-SPI token",
            element.id
        )));
    };
    // Desktop control, native XTest input and mutating AT-SPI actions all
    // share this one lock so another session cannot interleave input or a
    // semantic action on the same desktop.
    let lease = TargetLocks::global()
        .lock_across_processes(DESKTOP)
        .await
        .with_meta(owner, session_generation, mutation_epoch);
    let lock_key = lease.key().to_string();
    let lock_owner = lease.meta().map(|meta| meta.owner.clone());
    let action_for_task = action.clone();
    let outcome = tokio::task::spawn_blocking(move || {
        let mut service = crate::platform_linux::atspi::shared_service();
        let look = match service.look_for_ax_action(&token, &action_for_task) {
            Ok(look) => look,
            Err(error) => return Err(error),
        };
        service.perform_look(look.id)
    })
    .await
    .map_err(|e| ComputerError::ToolFailed(format!("AT-SPI action task failed: {e}")))?;
    drop(lease);

    match outcome {
        Ok(report) => {
            let evidence = report.evidence();
            let mut result = if report.success {
                ActionResult::success(report.message.clone())
            } else {
                ActionResult::error(report.message.clone())
            };
            let data = serde_json::json!({
                "backend": report.backend,
                "generation": report.generation,
                "look_id": report.look_id,
                "accepted": report.accepted,
                "verified": report.verified,
                "effect": report.effect.as_str(),
                "delivery": report.delivery.as_str(),
                "retry": report.retry.as_str(),
                "readback": report.readback,
                "readback_error": report.readback_error,
                "recovery": report.recovery,
                "lock": { "key": lock_key, "owner": lock_owner },
            });
            result = result.with_data(data).with_evidence(evidence);
            Ok(result)
        }
        Err(error) => match error {
            crate::platform_linux::atspi::AtspiError::Protected(reason) => {
                Ok(protected_refusal(reason))
            }
            crate::platform_linux::atspi::AtspiError::UnsupportedAction(reason) => {
                Err(ComputerError::UnsupportedPlatform(reason))
            }
            crate::platform_linux::atspi::AtspiError::AmbiguousAction(reason) => Ok(ax_refusal(
                format!("ambiguous accessibility action: {reason}"),
                "re-observe the application and choose an unambiguous control",
            )),
            crate::platform_linux::atspi::AtspiError::UnknownElement(reason)
            | crate::platform_linux::atspi::AtspiError::StaleLook(reason) => Ok(ax_refusal(
                format!("stale or unknown accessibility element: {reason}"),
                "re-observe the application and use a fresh element id",
            )),
            other => Err(ComputerError::ToolFailed(other.to_string())),
        },
    }
}

// ── Wayland Adapter ────────────────────────────────────────────────────────

pub struct WaylandComputerAdapter {
    backend: Arc<dyn PlatformBackend>,
    /// Trees handed to callers, so an element id can be resolved back to the
    /// element it named.
    snapshots: SnapshotCache,
    /// Shared tracker for honest refusals; Wayland has no native desktop
    /// observation provider, so actions fail closed before dispatch.
    tracker: SharedObservationTracker,
}

impl WaylandComputerAdapter {
    pub fn new(backend: Arc<dyn PlatformBackend>) -> Self {
        Self::with_tracker(backend, SharedObservationTracker::default())
    }

    pub fn with_tracker(
        backend: Arc<dyn PlatformBackend>,
        tracker: SharedObservationTracker,
    ) -> Self {
        Self {
            backend,
            snapshots: SnapshotCache::new(8),
            tracker,
        }
    }

    pub fn tracker(&self) -> SharedObservationTracker {
        Arc::clone(&self.tracker)
    }

    /// Resolve a target and return only its coordinates.
    async fn resolve_click_point(&self, target: ClickTarget) -> Result<(i32, i32)> {
        let resolved = self.resolve_target(&target).await?;
        let point = resolved.coordinates()?;
        Ok((point.x, point.y))
    }
}

#[async_trait::async_trait]
impl ComputerAdapter for WaylandComputerAdapter {
    async fn screenshot(&self, region: Option<Rect>) -> Result<Screenshot> {
        crate::platform_common::screenshot_via_tool(
            self.backend.as_ref(),
            PlatformTool::WaylandScreenshot,
            region,
        )
        .await
    }

    async fn read_ui_tree(&self, app: Option<&str>) -> Result<Vec<UiElement>> {
        if crate::platform_linux::atspi_worker::native_atspi_enabled() {
            // Wayland has no native observation provider to infer a focused
            // root from. Require an exact app selector (positive PID or exact
            // application name) and fail closed instead of returning an
            // empty or guessed tree.
            let Some(requested) = app.map(str::trim).filter(|a| !a.is_empty()) else {
                return Err(ComputerError::ToolFailed(
                    "Wayland AT-SPI read requires an exact app selector; there is no native \
                     active-window observation to bind a root to"
                        .to_string(),
                ));
            };
            let selector = match requested.parse::<i32>() {
                Ok(pid) if pid > 0 => {
                    let mut selector =
                        crate::platform_linux::atspi_worker::RootSelector::by_pid(pid);
                    selector.process_generation =
                        crate::platform_linux::x11_native::process_generation(pid);
                    selector
                }
                _ => crate::platform_linux::atspi_worker::RootSelector {
                    app_name: Some(requested.to_string()),
                    ..Default::default()
                },
            };
            let tree = tokio::task::spawn_blocking(move || {
                let mut service = crate::platform_linux::atspi::shared_service();
                let limits = crate::platform_linux::atspi::TreeLimits {
                    max_depth: 3,
                    ..Default::default()
                };
                service
                    .read_tree(&selector, &limits)
                    .map_err(|e| e.to_string())
            })
            .await
            .map_err(|e| ComputerError::ToolFailed(format!("AT-SPI read task failed: {e}")))?
            .map_err(ComputerError::ToolFailed)?;
            let app_name = Some(requested.to_string())
                .or_else(|| tree.roots.first().and_then(|r| r.label.clone()));
            return Ok(self.snapshots.store(tree.roots, app_name).await.roots);
        }
        // Explicit legacy pyatspi reader (SYSCITY_LINUX_NATIVE_ATSPI=0).
        let args = if let Some(a) = app {
            serde_json::json!({ "app": a })
        } else {
            serde_json::json!({})
        };
        let data = crate::platform_common::accessibility_via_tool(
            self.backend.as_ref(),
            PlatformTool::WaylandAccessibility,
            args,
        )
        .await?;
        let elements = crate::parse_accessibility_elements(Some(&data));
        let app_name = data.get("app").and_then(|v| v.as_str()).map(String::from);
        // The returned ids are only resolvable because the tree is cached.
        Ok(self.snapshots.store(elements, app_name).await.roots)
    }

    async fn display_geometry(&self) -> Result<crate::display::DisplayGeometry> {
        // Wayland's protocol does not publish a global logical coordinate
        // space; an empty geometry is "unknown", never a guess from local
        // macOS/Windows detection.
        Ok(crate::display::DisplayGeometry::new(Vec::new()))
    }

    async fn observation_binding(&self) -> Option<crate::ObservationBinding> {
        // No native observation provider exists for generic Wayland.
        None
    }

    async fn preflight(&self, _request: &PreflightRequest) -> PreflightVerdict {
        let caps = wayland::probe();
        let diagnostics = caps.diagnostics();
        let mut refusal = PreflightRefusal::for_code(PROVIDER_UNAVAILABLE);
        refusal.recovery = format!(
            "generic Wayland has no native observation/preflight provider; no action was \
             dispatched ({diagnostics})"
        );
        refusal.current_app = None;
        let verdict = PreflightVerdict::Refused(refusal);
        if !native_preflight_enforced() {
            tracing::warn!(
                code = PROVIDER_UNAVAILABLE,
                diagnostics = %diagnostics,
                "Wayland preflight refusal observed in diagnostics-only mode"
            );
            return PreflightVerdict::Proceed;
        }
        verdict
    }

    fn input_ready(&self) -> bool {
        wayland::probe().any_input()
    }

    async fn cleanup_input(&self) -> Result<CleanupReport> {
        Err(ComputerError::ToolFailed(
            "Wayland CLI input has no held-input ledger; held state cannot be verified".to_string(),
        ))
    }

    async fn perform_ax_action(
        &self,
        target: &ActionTarget,
        action: AxAction,
    ) -> Result<ActionResult> {
        let owner = format!("linux-wayland-atspi:{}", std::process::id());
        let result =
            perform_native_ax_action(target, action, &owner, 0, self.tracker.epoch()).await;
        let refused = result
            .as_ref()
            .ok()
            .and_then(|r| r.evidence.as_ref())
            .is_some_and(|e| e.effect == ActionEffect::Refused);
        if !refused {
            self.tracker.bump_epoch();
        }
        result
    }

    async fn execute(&self, action: DesktopAction) -> Result<ActionResult> {
        let mutating = crate::screen_state::is_screen_mutating_action(&action)
            || matches!(
                action,
                DesktopAction::Hover { .. }
                    | DesktopAction::PointerMove { .. }
                    | DesktopAction::ClipboardSet { .. }
            );
        let result = async {
            match action {
            DesktopAction::Screenshot { region } => {
                let ss = self.screenshot(region).await?;
                Ok(ActionResult::success("screenshot captured")
                    .with_data(serde_json::to_value(&ss).unwrap_or_default()))
            }
            DesktopAction::Click { target, button } => {
                let (x, y) = self.resolve_click_point(target).await?;
                let btn_num = match button {
                    MouseButton::Left => 1,
                    MouseButton::Middle => 2,
                    MouseButton::Right => 3,
                };
                let args = serde_json::json!({
                    "action": "click", "x": x, "y": y, "button": btn_num,
                });
                crate::platform_common::run_action_tool(
                    self.backend.as_ref(),
                    PlatformTool::WaylandDesktopControl,
                    args,
                    "desktop control not found",
                )
                .await
            }
            DesktopAction::DoubleClick { target, button } => {
                let (x, y) = self.resolve_click_point(target).await?;
                let btn_num = match button {
                    MouseButton::Left => 1,
                    MouseButton::Middle => 2,
                    MouseButton::Right => 3,
                };
                let args = serde_json::json!({
                    "action": "double_click", "x": x, "y": y, "button": btn_num,
                });
                crate::platform_common::run_action_tool(
                    self.backend.as_ref(),
                    PlatformTool::WaylandDesktopControl,
                    args,
                    "desktop control not found",
                )
                .await
            }
            DesktopAction::Scroll { target, direction, amount } => {
                let (x, y) = self.resolve_click_point(target).await?;
                let dir_str = match direction {
                    crate::ScrollDirection::Up => "up",
                    crate::ScrollDirection::Down => "down",
                    crate::ScrollDirection::Left => "left",
                    crate::ScrollDirection::Right => "right",
                };
                let args = serde_json::json!({
                    "action": "scroll", "x": x, "y": y, "direction": dir_str, "amount": amount,
                });
                crate::platform_common::run_action_tool(
                    self.backend.as_ref(),
                    PlatformTool::WaylandDesktopControl,
                    args,
                    "desktop control not found",
                )
                .await
            }
            DesktopAction::Drag { from, to } => {
                let (from_x, from_y) = self.resolve_click_point(from).await?;
                let (to_x, to_y) = self.resolve_click_point(to).await?;
                let args = serde_json::json!({
                    "action": "drag", "from_x": from_x, "from_y": from_y, "to_x": to_x, "to_y": to_y,
                });
                crate::platform_common::run_action_tool(
                    self.backend.as_ref(),
                    PlatformTool::WaylandDesktopControl,
                    args,
                    "desktop control not found",
                )
                .await
            }
            DesktopAction::Hover { target } => {
                let (x, y) = self.resolve_click_point(target).await?;
                self.move_pointer(x, y, true).await
            }
            DesktopAction::PointerMove { to } => self.move_pointer(to.x, to.y, false).await,
            DesktopAction::CloseWindow { title_pattern } => {
                let args = serde_json::json!({
                    "action": "close_window", "name": title_pattern,
                });
                crate::platform_common::run_action_tool(
                    self.backend.as_ref(),
                    PlatformTool::WaylandDesktopControl,
                    args,
                    "desktop control not found",
                )
                .await
            }
            DesktopAction::Type { text, .. } => {
                let args = serde_json::json!({ "action": "type", "text": text });
                crate::platform_common::run_action_tool(
                    self.backend.as_ref(),
                    PlatformTool::WaylandDesktopControl,
                    args,
                    "desktop control not found",
                )
                .await
            }
            DesktopAction::KeyPress { keys } => {
                let args = serde_json::json!({ "action": "key", "keys": keys });
                crate::platform_common::run_action_tool(
                    self.backend.as_ref(),
                    PlatformTool::WaylandDesktopControl,
                    args,
                    "desktop control not found",
                )
                .await
            }
            DesktopAction::ClipboardGet => {
                let args = serde_json::json!({ "action": "get" });
                crate::platform_common::run_action_tool(
                    self.backend.as_ref(),
                    PlatformTool::WaylandClipboard,
                    args,
                    "clipboard tool not found",
                )
                .await
            }
            DesktopAction::ClipboardSet { text } => {
                let args = serde_json::json!({ "action": "set", "text": text });
                crate::platform_common::run_action_tool(
                    self.backend.as_ref(),
                    PlatformTool::WaylandClipboard,
                    args,
                    "clipboard tool not found",
                )
                .await
            }
            DesktopAction::LaunchApp { name, wait_for_ready, .. } => {
                let result = tokio::process::Command::new(&name).spawn().map_err(|e| {
                    ComputerError::ToolFailed(format!("Failed to launch {}: {}", name, e))
                })?;
                drop(result);
                if wait_for_ready {
                    let ready = self
                        .wait_for(
                            WaitCondition::ProcessRunning { name: name.clone() },
                            Duration::from_secs(10),
                        )
                        .await?;
                    if !ready {
                        return Ok(ActionResult::error(format!(
                            "Launched {} but it did not appear within 10s",
                            name
                        )));
                    }
                }
                Ok(ActionResult::success(format!("Launched {}", name)))
            }
            DesktopAction::ActivateWindow { title_pattern } => {
                let args = serde_json::json!({
                    "action": "activate_window",
                    "name": title_pattern,
                });
                crate::platform_common::run_action_tool(
                    self.backend.as_ref(),
                    PlatformTool::WaylandDesktopControl,
                    args,
                    "desktop control not found",
                )
                .await
            }
            DesktopAction::Wait { milliseconds } => {
                tokio::time::sleep(Duration::from_millis(milliseconds)).await;
                Ok(ActionResult::success(format!("Waited {}ms", milliseconds)))
            }
            DesktopAction::GetSystemStatus => {
                let status = tokio::task::spawn_blocking(|| {
                    let mut monitor = crate::system::SystemMonitor::new();
                    monitor.get_status()
                })
                .await
                .map_err(|e| ComputerError::Other(format!("System monitor failed: {}", e)))?;
                Ok(ActionResult::success("System status retrieved")
                    .with_data(serde_json::to_value(&status).unwrap_or_default()))
            }
            DesktopAction::ListProcesses { filter, limit } => {
                let procs = tokio::task::spawn_blocking(move || {
                    let mut monitor = crate::system::SystemMonitor::new();
                    monitor.list_processes(filter.as_deref(), limit)
                })
                .await
                .map_err(|e| ComputerError::Other(format!("Process list failed: {}", e)))?;
                Ok(ActionResult::success(format!("Found {} processes", procs.len()))
                    .with_data(serde_json::to_value(&procs).unwrap_or_default()))
            }
            DesktopAction::KillProcess { pid, name, force } => {
                let killed_pid = tokio::task::spawn_blocking(move || {
                    let mut monitor = crate::system::SystemMonitor::new();
                    monitor.kill_process(pid, name.as_deref(), force)
                })
                .await
                .map_err(|e| ComputerError::Other(format!("Kill failed: {}", e)))??;
                Ok(ActionResult::success(format!("Killed process {}", killed_pid)))
            }
            DesktopAction::RestartProcess { pid, name, force } => {
                let new_pid = tokio::task::spawn_blocking(move || {
                    let mut monitor = crate::system::SystemMonitor::new();
                    monitor.restart_process(pid, name.as_deref(), force)
                })
                .await
                .map_err(|e| ComputerError::Other(format!("Restart failed: {}", e)))??;
                Ok(ActionResult::success(format!("Process restarted, new PID: {}", new_pid)))
            }
            DesktopAction::SetProcessPriority { pid, name, priority } => {
                let updated_pid = tokio::task::spawn_blocking(move || {
                    let mut monitor = crate::system::SystemMonitor::new();
                    monitor.set_process_priority(pid, name.as_deref(), priority)
                })
                .await
                .map_err(|e| ComputerError::Other(format!("Priority change failed: {}", e)))??;
                Ok(ActionResult::success(format!("Priority set for PID {}", updated_pid)))
            }
            // ── Window management ──────────────────────────────────────────
            DesktopAction::ListWindows
            | DesktopAction::GetWindowGeometry { .. }
            | DesktopAction::MoveWindow { .. }
            | DesktopAction::ResizeWindow { .. }
            | DesktopAction::MinimizeWindow { .. }
            | DesktopAction::MaximizeWindow { .. } => Err(ComputerError::UnsupportedPlatform(
                "Window management not available on Wayland".to_string(),
            )),
            DesktopAction::ReadUiTree { app } => {
                let tree = self.read_ui_tree(app.as_deref()).await?;
                Ok(ActionResult::success(serde_json::to_string(&tree).unwrap_or_default()))
            }
        }
        }
        .await;
        if mutating {
            // Any dispatch that may have reached the desktop invalidates
            // observations taken before it; the next action must re-observe.
            self.tracker.bump_epoch();
        }
        result
    }

    async fn wait_for(&self, condition: WaitCondition, timeout: Duration) -> Result<bool> {
        crate::platform_common::wait_for_condition(self, &condition, timeout).await
    }
}

impl WaylandComputerAdapter {
    /// The desktop-control operation this backend uses.
    fn desktop_control_tool(&self) -> PlatformTool {
        PlatformTool::WaylandDesktopControl
    }

    /// Move the pointer to a point through the desktop-control tool.
    ///
    /// A hover and a bare move are the same gesture to the platform — one
    /// `mousemove` with no button — so they share one path and differ only in
    /// what the result claims. `hovered` is what decides the sentence: a
    /// hover says the next capture answers the question, a move says nothing
    /// was pressed and nothing is being asked.
    async fn move_pointer(&self, x: i32, y: i32, hovered: bool) -> Result<ActionResult> {
        // Both Linux backends' schemas name the action `move`.
        let args = serde_json::json!({ "action": "move", "x": x, "y": y });
        let tool = self.desktop_control_tool();
        let result = self
            .backend
            .execute(tool, args)
            .await
            .ok_or_else(|| ComputerError::ToolFailed("desktop control not found".to_string()))?
            .map_err(|e| ComputerError::ToolFailed(e.to_string()))?;
        if !result.success {
            return Err(ComputerError::ToolFailed(
                result
                    .error
                    .unwrap_or_else(|| "the pointer did not move".to_string()),
            ));
        }
        if hovered {
            Ok(ActionResult::success(
                "the pointer is now over the target; the next capture shows whether the \
                     control reacted",
            )
            .with_data(serde_json::json!({ "pointer": { "x": x, "y": y } })))
        } else {
            Ok(ActionResult::success(format!(
                "the pointer moved to ({x}, {y}); nothing was pressed"
            )))
        }
    }

    async fn resolve_target(&self, target: &ClickTarget) -> Result<ActionTarget> {
        crate::platform_common::resolve_snapshot_target(self, &self.snapshots, target).await
    }
}

// ── Headless Adapter ───────────────────────────────────────────────────────
//
// The HeadlessComputerAdapter is now defined in `headless.rs` and re-exported
// from `computer::mod`.  This module only provides the Linux-specific factory.

// ── Factory ────────────────────────────────────────────────────────────────

#[async_trait::async_trait]
impl crate::platform_common::WaitHost for X11ComputerAdapter {
    async fn window_title_matches(&self, pattern: &str) -> bool {
        if self.native_ready() {
            let observation = self.native.observe();
            if observation.error.is_none() {
                return observation.windows.iter().any(|window| {
                    window
                        .title
                        .as_deref()
                        .is_some_and(|title| title.contains(pattern))
                        || window
                            .app_name
                            .as_deref()
                            .is_some_and(|name| name.contains(pattern))
                });
            }
            tracing::warn!(
                error = ?observation.error,
                "native X11 window title wait observation failed; falling back to legacy \
                 list_windows"
            );
        }
        let args = serde_json::json!({ "action": "list_windows" });
        if let Some(Ok(result)) = self
            .backend
            .execute(PlatformTool::X11DesktopControl, args)
            .await
        {
            result.output.contains(pattern)
        } else {
            false
        }
    }

    async fn process_running(&self, name: &str) -> bool {
        let output = tokio::process::Command::new("pidof")
            .arg(name)
            .output()
            .await;
        match output {
            Ok(out) => !out.stdout.is_empty(),
            _ => false,
        }
    }
}

#[async_trait::async_trait]
impl crate::platform_common::WaitHost for WaylandComputerAdapter {
    async fn window_title_matches(&self, pattern: &str) -> bool {
        // Wayland restricts window title introspection; fall back to checking
        // whether a process with that name is running.
        let output = tokio::process::Command::new("pidof")
            .arg(pattern)
            .output()
            .await;
        match output {
            Ok(out) => !out.stdout.is_empty(),
            _ => false,
        }
    }

    async fn process_running(&self, name: &str) -> bool {
        let output = tokio::process::Command::new("pidof")
            .arg(name)
            .output()
            .await;
        match output {
            Ok(out) => !out.stdout.is_empty(),
            _ => false,
        }
    }
}

/// Create the appropriate Linux adapter.
pub async fn create(backend: Arc<dyn PlatformBackend>) -> Result<Box<dyn ComputerAdapter>> {
    if crate::has_wayland() {
        Ok(Box::new(WaylandComputerAdapter::new(backend)))
    } else if crate::has_x11() {
        Ok(Box::new(X11ComputerAdapter::new(backend)))
    } else {
        // No display server: actually start an Xvfb virtual display. The
        // bare constructor has `virtual_display: None`, which made every GUI
        // action fail with NoDisplay while the Xvfb implementation sat unused.
        Ok(Box::new(super::HeadlessComputerAdapter::with_xvfb().await))
    }
}
