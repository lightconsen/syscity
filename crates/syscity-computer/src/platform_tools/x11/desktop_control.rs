//! Linux X11 desktop control tool using `xdotool`.

use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::process::Command;
use tokio::time::{timeout, Duration};
use tracing::info;

use crate::platform_linux::x11_input::{
    CleanupReport, InputError, InputOutcome, NativeInputBackend,
};
use crate::platform_linux::x11_native::{
    resolve_window, LinuxNativeBackend, WindowActionError, WindowManagementCapabilities,
    WindowOperation, BACKEND_X11_NATIVE,
};
use crate::platform_tools::target_lock::{TargetLease, TargetLocks, DESKTOP};
use crate::platform_tools::{create_schema, Tool, ToolContext, ToolExecutionResult};
use crate::types::{ActionEffect, DeliveryDisposition, RetryDisposition, Rung};

/// Action to perform on the X11 desktop.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DesktopAction {
    /// Get active window info.
    Inspect,
    /// Click at coordinates or on a window.
    Click {
        x: Option<i32>,
        y: Option<i32>,
        window_id: Option<String>,
        button: Option<u8>,
    },
    /// Type text.
    Type { text: String },
    /// Press keyboard keys.
    Key { keys: Vec<String> },
    /// Get window list.
    ListWindows,
    /// Activate a window by name or ID.
    ActivateWindow {
        name: Option<String>,
        window_id: Option<String>,
    },
}

/// The desktop lock for one tool call.
///
/// Takes a previously retained lease when cleanup failed on an earlier call,
/// otherwise acquires the shared [`DESKTOP`] lock with its holder metadata.
/// Dropping it normally releases the lock; [`DesktopLease::retain`] keeps it
/// held so a second caller cannot interleave with input whose release could
/// not be verified.
struct DesktopLease {
    lease: Option<TargetLease>,
    /// True when this call took over a lease retained because cleanup was
    /// still pending; such a lease must not be released by a call that did
    /// not verify cleanup.
    from_retained: bool,
}

impl DesktopLease {
    async fn acquire(owner: String, session_generation: u64, mutation_epoch: u64) -> Self {
        if let Some(lease) = TargetLocks::global().take_retained_lease(DESKTOP) {
            return Self {
                lease: Some(lease),
                from_retained: true,
            };
        }
        let lease = TargetLocks::global()
            .lock_across_processes(DESKTOP)
            .await
            .with_meta(owner, session_generation, mutation_epoch);
        Self {
            lease: Some(lease),
            from_retained: false,
        }
    }

    fn retain(&mut self) {
        if let Some(lease) = self.lease.take() {
            let owner = lease
                .meta()
                .map(|meta| meta.owner.clone())
                .unwrap_or_else(|| "linux-x11-tool".to_string());
            if let Some(replaced) = TargetLocks::global().retain_lease(lease) {
                tracing::warn!(
                    owner = %owner,
                    "a retained desktop lease was replaced while held input cleanup was pending; \
                     the previous lease is released"
                );
                drop(replaced);
            }
        }
    }
}

/// Desktop control tool for Linux X11 via `xdotool`.
#[derive(Debug)]
pub struct DesktopControlTool;

impl Default for DesktopControlTool {
    fn default() -> Self {
        Self::new()
    }
}

impl DesktopControlTool {
    pub fn new() -> Self {
        Self
    }

    /// Move, press, move, release — with a Release Guard.
    ///
    /// The button goes down before the second move. If that move fails (or
    /// xdotool cannot be run at all) the obvious `?` would skip `mouseup` and
    /// leave the left button held: every later click in every app then arrives
    /// as part of the drag. The release is attempted unconditionally, and the
    /// result says which path ran.
    async fn drag_with_options(
        from_x: i64,
        from_y: i64,
        to_x: i64,
        to_y: i64,
        duration_ms: Option<u64>,
        steps: Option<u32>,
    ) -> crate::Result<ToolExecutionResult> {
        let moved_to_start =
            Self::run_xdotool(&["mousemove", &format!("{}", from_x), &format!("{}", from_y)]).await;
        if !matches!(moved_to_start, Ok((true, _, _))) {
            // Nothing is held yet, so there is nothing to release.
            let err = match moved_to_start {
                Ok((_, _, err)) => err,
                Err(e) => e.to_string(),
            };
            return Ok(ToolExecutionResult::error(format!("Drag failed: {}", err)));
        }

        let pressed = Self::run_xdotool(&["mousedown", "1"]).await;
        if !matches!(pressed, Ok((true, _, _))) {
            let err = match pressed {
                Ok((_, _, err)) => err,
                Err(e) => e.to_string(),
            };
            return Ok(ToolExecutionResult::error(format!("Drag failed: {}", err)));
        }

        let steps = steps
            .unwrap_or(if duration_ms.is_some() { 12 } else { 1 })
            .clamp(1, crate::types::MAX_DRAG_STEPS);
        let step_delay = Duration::from_millis(
            duration_ms
                .map(|ms| ms.min(crate::types::MAX_DRAG_DURATION_MS) / u64::from(steps))
                .unwrap_or(if steps > 1 { 10 } else { 0 }),
        );
        let mut moved: Result<(), String> = Ok(());
        for step in 1..=steps {
            let progress = f64::from(step) / f64::from(steps);
            let x = from_x + ((to_x - from_x) as f64 * progress).round() as i64;
            let y = from_y + ((to_y - from_y) as f64 * progress).round() as i64;
            match Self::run_xdotool(&["mousemove", &x.to_string(), &y.to_string()]).await {
                Ok((true, _, _)) => {}
                Ok((_, _, err)) => {
                    moved = Err(err);
                    break;
                }
                Err(e) => {
                    moved = Err(e.to_string());
                    break;
                }
            }
            if !step_delay.is_zero() {
                tokio::time::sleep(step_delay).await;
            }
        }
        // Whatever the move did, the button is down; it must come up.
        let (released, _, release_err) = Self::run_xdotool(&["mouseup", "1"])
            .await
            .unwrap_or_else(|e| (false, String::new(), e.to_string()));

        Ok(drag_outcome(moved, released, &release_err, from_x, from_y, to_x, to_y))
    }

    fn native_diagnostics_json(d: crate::platform_linux::x11_native::X11Diagnostics) -> Value {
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

    fn parse_native_button(value: u64) -> Result<crate::types::MouseButton, String> {
        match value {
            1 => Ok(crate::types::MouseButton::Left),
            2 => Ok(crate::types::MouseButton::Middle),
            3 => Ok(crate::types::MouseButton::Right),
            other => Err(format!(
                "unsupported mouse button {other}; expected 1 (left), 2 (middle) or 3 (right)"
            )),
        }
    }

    fn parse_native_scroll(value: &str) -> Result<crate::types::ScrollDirection, String> {
        match value {
            "up" => Ok(crate::types::ScrollDirection::Up),
            "down" => Ok(crate::types::ScrollDirection::Down),
            "left" => Ok(crate::types::ScrollDirection::Left),
            "right" => Ok(crate::types::ScrollDirection::Right),
            other => Err(format!(
                "unsupported scroll direction {other:?}; expected up, down, left or right"
            )),
        }
    }

    fn native_i32(value: i64, label: &str) -> Result<i32, String> {
        i32::try_from(value).map_err(|_| format!("{label} {value} is outside the i32 range"))
    }

    /// Parse tool arguments for an EWMH window mutation, or return `None`
    /// when `action` is not a window mutation. Argument errors are returned
    /// as text so the caller can label them with structured evidence.
    fn parse_window_mutation(
        action: &str,
        args: &Value,
    ) -> Option<Result<(String, WindowOperation), String>> {
        let name = args
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let window_id = args
            .get("window_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let query = match action {
            "activate_window" | "close_window" => window_id.or(name),
            "move_window" | "resize_window" | "minimize_window" | "maximize_window" => {
                name.or(window_id)
            }
            _ => return None,
        };
        let operation = match action {
            "activate_window" => WindowOperation::Activate,
            "close_window" => WindowOperation::Close,
            "move_window" => {
                let Some(x) = args.get("x").and_then(Value::as_i64) else {
                    return Some(Err("Provide 'name', 'x', 'y' for move_window".to_string()));
                };
                let Some(y) = args.get("y").and_then(Value::as_i64) else {
                    return Some(Err("Provide 'name', 'x', 'y' for move_window".to_string()));
                };
                match (Self::native_i32(x, "x"), Self::native_i32(y, "y")) {
                    (Ok(x), Ok(y)) => WindowOperation::Move { x, y },
                    (Err(error), _) | (_, Err(error)) => return Some(Err(error)),
                }
            }
            "resize_window" => {
                let Some(width) = args.get("width").and_then(Value::as_u64) else {
                    return Some(Err(
                        "Provide 'name', 'width', 'height' for resize_window".to_string()
                    ));
                };
                let Some(height) = args.get("height").and_then(Value::as_u64) else {
                    return Some(Err(
                        "Provide 'name', 'width', 'height' for resize_window".to_string()
                    ));
                };
                let width = match u32::try_from(width) {
                    Ok(width) => width,
                    Err(_) => {
                        return Some(Err(format!("width {width} is outside the 32-bit range")))
                    }
                };
                let height = match u32::try_from(height) {
                    Ok(height) => height,
                    Err(_) => {
                        return Some(Err(format!("height {height} is outside the 32-bit range")))
                    }
                };
                WindowOperation::Resize { width, height }
            }
            "minimize_window" => WindowOperation::Minimize,
            "maximize_window" => WindowOperation::Maximize,
            _ => return None,
        };
        let Some(query) = query else {
            return Some(Err(match action {
                "activate_window" | "close_window" => "Provide 'name' or 'window_id'".to_string(),
                "resize_window" => {
                    "Provide 'name', 'width', 'height' for resize_window".to_string()
                }
                _ => format!("Provide 'name' for {action}"),
            }));
        };
        Some(Ok((query.to_string(), operation)))
    }

    fn window_refusal_code(backend: &LinuxNativeBackend) -> &'static str {
        if backend.is_available() {
            "ewmh_unavailable"
        } else {
            "provider_unavailable"
        }
    }

    fn native_window_refusal(
        action: &str,
        backend: &LinuxNativeBackend,
        error: &WindowActionError,
        capabilities: Option<&WindowManagementCapabilities>,
    ) -> ToolExecutionResult {
        ToolExecutionResult::error(format!(
            "Native X11 {action} refused ({}): {}",
            error.code, error.reason
        ))
        .with_data(serde_json::json!({
            "backend": BACKEND_X11_NATIVE,
            "action": action,
            "refusal_code": error.code,
            "reason": error.reason,
            "recovery": error.recovery,
            "capabilities": capabilities,
            "evidence": {
                "rung": Rung::Pixel.rung_name(),
                "effect": ActionEffect::Refused.as_str(),
                "delivered": DeliveryDisposition::NotDelivered.as_str(),
                "retry": RetryDisposition::Safe.as_str(),
                "recovery": error.recovery,
                "backend": BACKEND_X11_NATIVE,
            },
            "diagnostics": Self::native_diagnostics_json(backend.diagnostics()),
        }))
    }

    fn native_window_argument_error(action: &str, reason: String) -> ToolExecutionResult {
        ToolExecutionResult::error(reason.clone()).with_data(serde_json::json!({
            "backend": BACKEND_X11_NATIVE,
            "action": action,
            "refusal_code": "invalid_arguments",
            "reason": reason,
            "evidence": {
                "rung": Rung::Pixel.rung_name(),
                "effect": ActionEffect::Refused.as_str(),
                "delivered": DeliveryDisposition::NotDelivered.as_str(),
                "retry": RetryDisposition::Safe.as_str(),
                "recovery": "fix the tool arguments and retry",
                "backend": BACKEND_X11_NATIVE,
            },
        }))
    }

    fn native_window_success(
        action: &str,
        backend: &LinuxNativeBackend,
        report: &crate::platform_linux::x11_native::WindowActionReport,
    ) -> ToolExecutionResult {
        let label = report
            .window
            .title
            .clone()
            .or_else(|| report.window.app_name.clone())
            .unwrap_or_else(|| report.window_id.clone());
        let message = match action {
            "activate_window" => {
                format!("Activated window {} ({label}) via native EWMH", report.window_id)
            }
            "close_window" => {
                format!("Closed window {} ({label}) via native EWMH", report.window_id)
            }
            "minimize_window" => {
                format!("Minimized window {} ({label}) via native EWMH", report.window_id)
            }
            "maximize_window" => {
                format!("Maximized window {} ({label}) via native EWMH", report.window_id)
            }
            "move_window" => format!("Moved window {} ({label}) via native EWMH", report.window_id),
            "resize_window" => {
                format!("Resized window {} ({label}) via native EWMH", report.window_id)
            }
            _ => format!("{} via native EWMH", report.window_id),
        };
        ToolExecutionResult::success(message).with_data(serde_json::json!({
            "backend": BACKEND_X11_NATIVE,
            "action": action,
            "window_id": report.window_id,
            "window": &report.window,
            "mapped_before": report.mapped_before,
            "minimized_before": report.minimized_before,
            "capabilities": &report.capabilities,
            "evidence": {
                "rung": Rung::Pixel.rung_name(),
                "effect": ActionEffect::Unverifiable.as_str(),
                "delivered": DeliveryDisposition::DeliveredUnverified.as_str(),
                "retry": RetryDisposition::Unsafe.as_str(),
                "recovery": "EWMH request was sent to the window manager; re-observe the desktop to verify the effect before retrying",
                "backend": BACKEND_X11_NATIVE,
            },
            "diagnostics": Self::native_diagnostics_json(backend.diagnostics()),
        }))
    }

    /// Execute one native EWMH window mutation and shape its result.
    fn try_native_window_mutation(
        action: &str,
        args: &Value,
        backend: &LinuxNativeBackend,
    ) -> Option<ToolExecutionResult> {
        let parsed = Self::parse_window_mutation(action, args)?;
        let (query, operation) = match parsed {
            Ok(parsed) => parsed,
            Err(reason) => {
                return Some(Self::native_window_argument_error(action, reason));
            }
        };
        let capabilities = match backend.window_capabilities() {
            Ok(capabilities) => capabilities,
            Err(error) => return Some(Self::native_window_refusal(action, backend, &error, None)),
        };
        if !capabilities.supports(operation) {
            let error =
                WindowActionError::unsupported(&operation, capabilities.refusal_reason(operation));
            return Some(Self::native_window_refusal(action, backend, &error, Some(&capabilities)));
        }
        if let Err(error) = operation.validate() {
            return Some(Self::native_window_refusal(action, backend, &error, Some(&capabilities)));
        }
        match backend.mutate_window(&query, operation, false) {
            Ok(report) => Some(Self::native_window_success(action, backend, &report)),
            Err(error) => {
                Some(Self::native_window_refusal(action, backend, &error, Some(&capabilities)))
            }
        }
    }

    fn native_outcome_result(
        action: &str,
        backend: &LinuxNativeBackend,
        outcome: Result<InputOutcome, InputError>,
        cleanup: Option<Result<CleanupReport, InputError>>,
        lease: &mut DesktopLease,
        summary: String,
    ) -> crate::Result<ToolExecutionResult> {
        let diagnostics = Self::native_diagnostics_json(backend.diagnostics());
        let cleanup_failed = cleanup.as_ref().is_some_and(|result| match result {
            Ok(report) => !report.verified || report.remaining > 0,
            Err(_) => true,
        });
        if cleanup_failed {
            // Held input may still be down: keep the desktop lock and refuse
            // new input until cleanup succeeds instead of silently unlocking.
            lease.retain();
        }
        let cleanup_value = match &cleanup {
            Some(Ok(report)) => serde_json::json!({ "ok": true, "report": report }),
            Some(Err(error)) => serde_json::json!({ "ok": false, "error": error.to_string() }),
            None => Value::Null,
        };
        match outcome {
            Ok(outcome) => {
                let delivered = outcome.accepted && outcome.delivered;
                let message = if delivered {
                    format!("{summary} (backend x11_native, {} event(s))", outcome.events_sent)
                } else {
                    format!(
                        "{summary} (backend x11_native, accepted={} delivered={} uncertain={})",
                        outcome.accepted, outcome.delivered, outcome.uncertain
                    )
                };
                let result = if delivered {
                    ToolExecutionResult::success(message)
                } else {
                    ToolExecutionResult::error(message)
                };
                let (effect, delivery, retry, recovery) = if delivered {
                    (
                        ActionEffect::Unverifiable,
                        DeliveryDisposition::DeliveredUnverified,
                        RetryDisposition::Unsafe,
                        "input was injected; re-observe the screen to verify the effect",
                    )
                } else if outcome.uncertain {
                    (
                        ActionEffect::Partial,
                        DeliveryDisposition::DeliveryUncertain,
                        RetryDisposition::Unsafe,
                        "input dispatch was uncertain; inspect the screen and run cleanup before retrying",
                    )
                } else {
                    (
                        ActionEffect::Refused,
                        DeliveryDisposition::NotDelivered,
                        RetryDisposition::Safe,
                        "input was not delivered; re-observe the screen and retry",
                    )
                };
                let result = result.with_data(serde_json::json!({
                    "backend": BACKEND_X11_NATIVE,
                    "action": action,
                    "outcome": outcome,
                    "cleanup": cleanup_value,
                    "diagnostics": diagnostics,
                    "evidence": {
                        "rung": Rung::Pixel.rung_name(),
                        "effect": effect.as_str(),
                        "delivered": delivery.as_str(),
                        "retry": retry.as_str(),
                        "recovery": recovery,
                        "backend": BACKEND_X11_NATIVE,
                    },
                }));
                Ok(result)
            }
            Err(error) => {
                let mut message = format!("Native X11 {action} failed: {error}");
                if let Some(Err(cleanup_error)) = &cleanup {
                    message.push_str(&format!("; cleanup failed: {cleanup_error}"));
                } else if let Some(Ok(report)) = &cleanup {
                    if !report.verified || report.remaining > 0 {
                        message.push_str(&format!(
                            "; cleanup left {} held item(s) (verified={}): {:?}",
                            report.remaining, report.verified, report.error
                        ));
                    }
                }
                let (effect, delivery, retry, recovery, uncertain) = match &error {
                    InputError::Partial { uncertain, .. } => (
                        ActionEffect::Partial,
                        if *uncertain {
                            DeliveryDisposition::DeliveryUncertain
                        } else {
                            DeliveryDisposition::DeliveredUnverified
                        },
                        RetryDisposition::Unsafe,
                        "input failed after dispatch; inspect the screen and run cleanup before retrying",
                        *uncertain,
                    ),
                    InputError::CleanupFailed { .. } => (
                        ActionEffect::Partial,
                        DeliveryDisposition::DeliveryUncertain,
                        RetryDisposition::Unsafe,
                        "cleanup failed; input remains unavailable until cleanup succeeds; inspect the screen",
                        true,
                    ),
                    InputError::Unavailable(_)
                    | InputError::NotReady(_)
                    | InputError::Text(_)
                    | InputError::InvalidScroll(_)
                    | InputError::OwnerMismatch { .. } => (
                        ActionEffect::Refused,
                        DeliveryDisposition::NotDelivered,
                        RetryDisposition::Safe,
                        "input was refused before dispatch; fix the capability/keymap and re-observe",
                        false,
                    ),
                };
                let result = ToolExecutionResult::error(message);
                Ok(result.with_data(serde_json::json!({
                    "backend": BACKEND_X11_NATIVE,
                    "action": action,
                    "error": error.to_string(),
                    "uncertain": uncertain,
                    "cleanup": cleanup_value,
                    "diagnostics": diagnostics,
                    "evidence": {
                        "rung": Rung::Pixel.rung_name(),
                        "effect": effect.as_str(),
                        "delivered": delivery.as_str(),
                        "retry": retry.as_str(),
                        "recovery": recovery,
                        "backend": BACKEND_X11_NATIVE,
                    },
                })))
            }
        }
    }

    async fn run_native_cleanup(
        input: Arc<NativeInputBackend>,
    ) -> Result<CleanupReport, InputError> {
        let owner = input.owner().to_string();
        match tokio::task::spawn_blocking(move || input.cleanup(&owner)).await {
            Ok(result) => result,
            Err(join_error) => Err(InputError::CleanupFailed {
                message: format!("cleanup task failed: {join_error}"),
                report: Box::new(CleanupReport {
                    owner: "linux-x11".to_string(),
                    verified: false,
                    error: Some(format!("cleanup task failed: {join_error}")),
                    ..CleanupReport::default()
                }),
            }),
        }
    }

    /// Whether an action injects input (as opposed to observing or mutating
    /// the desktop).
    fn native_input_action(action: &str) -> bool {
        matches!(action, "click" | "double_click" | "type" | "key" | "scroll" | "drag" | "move")
    }

    /// Whether an action is an EWMH window management read or mutation.
    fn native_window_action(action: &str) -> bool {
        matches!(
            action,
            "list_windows"
                | "get_window_geometry"
                | "activate_window"
                | "close_window"
                | "move_window"
                | "resize_window"
                | "minimize_window"
                | "maximize_window"
        )
    }

    /// Whether an action can run on the native X11 backend.
    fn native_action(action: &str) -> bool {
        Self::native_input_action(action)
            || Self::native_window_action(action)
            || matches!(action, "inspect")
    }

    /// Execute through the native X11/XTest/EWMH backend. Every native action
    /// returns `Some`, including structured refusals when the backend or an
    /// EWMH capability is unavailable; `None` is reserved for actions the
    /// native path does not own. The legacy xdotool/wmctrl path runs only
    /// when `SYSCITY_LINUX_NATIVE_X11=0`.
    async fn try_native_x11(
        &self,
        action: &str,
        args: &Value,
        backend: &LinuxNativeBackend,
        lease: &mut DesktopLease,
    ) -> Option<crate::Result<ToolExecutionResult>> {
        if !Self::native_action(action) {
            return None;
        }

        if action == "inspect" {
            let observation = backend.observe();
            let active = observation
                .active_window
                .as_deref()
                .and_then(|id| observation.windows.iter().find(|w| w.id == id));
            let window_id = observation
                .active_window
                .clone()
                .or_else(|| observation.focus_window.clone())
                .unwrap_or_else(|| "unknown".to_string());
            let window_name = active
                .and_then(|w| w.title.clone())
                .or_else(|| observation.active_app.clone())
                .unwrap_or_else(|| "unknown".to_string());
            let pid = observation
                .active_pid
                .map(|p| p.to_string())
                .unwrap_or_else(|| "unknown".to_string());
            let geo = active
                .and_then(|w| w.bounds)
                .map(|b| format!("{},{} {}x{}", b.x, b.y, b.width, b.height))
                .unwrap_or_else(|| "unknown".to_string());
            let output = format!(
                "Active window:\n  ID: {}\n  Name: {}\n  PID: {}\n  Geometry: {}",
                window_id, window_name, pid, geo
            );
            let mut result = if observation.error.is_none() {
                ToolExecutionResult::success(output)
            } else {
                ToolExecutionResult::error(format!(
                    "{output}\nObservation error: {}",
                    observation.error.clone().unwrap_or_default()
                ))
            };
            result = result.with_data(serde_json::json!({
                "backend": BACKEND_X11_NATIVE,
                "window_id": window_id,
                "window_name": window_name,
                "pid": pid,
                "geometry": geo,
                "app": observation.active_app,
                "process_generation": observation.process_generation,
                "refusal_code": observation.error.as_ref().map(|_| Self::window_refusal_code(backend)),
                "windows_complete": observation.windows_complete,
                "observation": observation,
                "diagnostics": Self::native_diagnostics_json(backend.diagnostics()),
            }));
            return Some(Ok(result));
        }

        if action == "list_windows" {
            let capabilities = match backend.window_capabilities() {
                Ok(capabilities) => capabilities,
                Err(error) => {
                    return Some(Ok(Self::native_window_refusal(action, backend, &error, None)))
                }
            };
            if !capabilities.list_windows {
                let error = WindowActionError::ewmh_unavailable(
                    capabilities
                        .reason
                        .clone()
                        .unwrap_or_else(|| "EWMH window listing is unavailable".to_string()),
                );
                return Some(Ok(Self::native_window_refusal(
                    action,
                    backend,
                    &error,
                    Some(&capabilities),
                )));
            }
            let observation = backend.observe();
            let lines = observation
                .windows
                .iter()
                .map(|w| {
                    let bounds = w
                        .bounds
                        .map(|b| format!("{}+{}+{}x{}", b.x, b.y, b.width, b.height))
                        .unwrap_or_else(|| "unknown".to_string());
                    format!(
                        "{}\t{}\t{}\t{}",
                        w.id,
                        w.app_name.clone().unwrap_or_else(|| "?".to_string()),
                        w.title.clone().unwrap_or_default(),
                        bounds
                    )
                })
                .collect::<Vec<_>>()
                .join("\n");
            let mut result = if observation.windows_complete {
                ToolExecutionResult::success(format!("Windows:\n{lines}"))
            } else {
                let reason = observation
                    .error
                    .clone()
                    .unwrap_or_else(|| "EWMH client list unavailable".to_string());
                ToolExecutionResult::error(format!(
                    "Window list is incomplete ({}):\n{lines}",
                    reason
                ))
                .with_data(serde_json::json!({
                    "refusal_code": Self::window_refusal_code(backend),
                    "reason": reason,
                }))
            };
            result = result.with_data(serde_json::json!({
                "backend": BACKEND_X11_NATIVE,
                "windows": observation.windows,
                "windows_complete": observation.windows_complete,
                "capabilities": capabilities,
                "error": observation.error,
                "diagnostics": Self::native_diagnostics_json(backend.diagnostics()),
            }));
            return Some(Ok(result));
        }

        if action == "get_window_geometry" {
            let Some(name) = args.get("name").and_then(|v| v.as_str()) else {
                return Some(Ok(Self::native_window_argument_error(
                    action,
                    "Provide 'name' for get_window_geometry".to_string(),
                )));
            };
            let capabilities = match backend.window_capabilities() {
                Ok(capabilities) => capabilities,
                Err(error) => {
                    return Some(Ok(Self::native_window_refusal(action, backend, &error, None)))
                }
            };
            if !capabilities.get_window_geometry {
                let error = WindowActionError::ewmh_unavailable(
                    capabilities.reason.clone().unwrap_or_else(|| {
                        "EWMH window geometry observation is unavailable".to_string()
                    }),
                );
                return Some(Ok(Self::native_window_refusal(
                    action,
                    backend,
                    &error,
                    Some(&capabilities),
                )));
            }
            let observation = backend.observe();
            if observation.error.is_some() || !observation.windows_complete {
                let reason = observation
                    .error
                    .clone()
                    .unwrap_or_else(|| "EWMH client list unavailable".to_string());
                let code = Self::window_refusal_code(backend);
                let error = WindowActionError::new(
                    code,
                    reason,
                    "restore native X11 EWMH observation, re-observe, then retry",
                );
                return Some(Ok(Self::native_window_refusal(
                    action,
                    backend,
                    &error,
                    Some(&capabilities),
                )));
            }
            let first = match resolve_window(&observation.windows, name, false, true) {
                Ok(window) => window,
                Err(error) => {
                    return Some(Ok(Self::native_window_refusal(
                        action,
                        backend,
                        &error,
                        Some(&capabilities),
                    )))
                }
            };
            let Some(bounds) = first.bounds else {
                let error = WindowActionError::new(
                    crate::platform_linux::x11_native::INVALID_WINDOW_GEOMETRY,
                    format!("window '{}' ({}) has no published bounds", name, first.id),
                    "wait for the window to map and publish bounds, re-observe, then retry",
                );
                return Some(Ok(Self::native_window_refusal(
                    action,
                    backend,
                    &error,
                    Some(&capabilities),
                )));
            };
            let result = ToolExecutionResult::success(format!(
                "{}: {}+{}+{}x{}",
                first.id, bounds.x, bounds.y, bounds.width, bounds.height
            ))
            .with_data(serde_json::json!({
                "backend": BACKEND_X11_NATIVE,
                "window_id": first.id,
                "x": bounds.x,
                "y": bounds.y,
                "width": bounds.width,
                "height": bounds.height,
                "window": first,
                "capabilities": capabilities,
                "diagnostics": Self::native_diagnostics_json(backend.diagnostics()),
            }));
            return Some(Ok(result));
        }

        if let Some(result) = Self::try_native_window_mutation(action, args, backend) {
            return Some(Ok(result));
        }

        let Some(input) = backend.input() else {
            let error = backend
                .input_error()
                .unwrap_or_else(|| "native XTest input unavailable".to_string());
            lease.retain();
            return Some(Ok(ToolExecutionResult::error(format!(
                "Native X11 input unavailable for '{action}': {error}"
            ))
            .with_data(serde_json::json!({
                "backend": BACKEND_X11_NATIVE,
                "action": action,
                "refusal_code": "provider_unavailable",
                "capability_available": false,
                "reason": error,
                "evidence": {
                    "rung": Rung::Pixel.rung_name(),
                    "effect": ActionEffect::Refused.as_str(),
                    "delivered": DeliveryDisposition::NotDelivered.as_str(),
                    "retry": RetryDisposition::Safe.as_str(),
                    "recovery": "restore the X11 XTEST connection and retry after re-observing",
                    "backend": BACKEND_X11_NATIVE,
                },
                "diagnostics": Self::native_diagnostics_json(backend.diagnostics()),
            }))));
        };
        if !backend.input_ready() {
            let reason = backend
                .unavailable_reason()
                .filter(|reason| !reason.is_empty())
                .unwrap_or_else(|| {
                    "held input cleanup is pending (input_ready=false); run cleanup before dispatching"
                        .to_string()
                });
            lease.retain();
            return Some(Ok(ToolExecutionResult::error(format!(
                "Native X11 input not ready for '{action}': {reason}"
            ))
            .with_data(serde_json::json!({
                "backend": BACKEND_X11_NATIVE,
                "action": action,
                "refusal_code": "input_not_ready",
                "reason": reason,
                "evidence": {
                    "rung": Rung::Pixel.rung_name(),
                    "effect": ActionEffect::Refused.as_str(),
                    "delivered": DeliveryDisposition::NotDelivered.as_str(),
                    "retry": RetryDisposition::Safe.as_str(),
                    "recovery": "release held input with cleanup, re-observe the screen, then retry",
                    "backend": BACKEND_X11_NATIVE,
                },
                "diagnostics": Self::native_diagnostics_json(backend.diagnostics()),
            }))));
        }

        // Output summary used for both success and error messages.
        match action {
            "click" | "double_click" => {
                let x = args.get("x").and_then(|v| v.as_i64());
                let y = args.get("y").and_then(|v| v.as_i64());
                let button_raw = args.get("button").and_then(|v| v.as_u64()).unwrap_or(1);
                let count = if action == "double_click" { 2 } else { 1 };
                let (x, y) = match (x, y) {
                    (Some(x), Some(y)) => {
                        match (Self::native_i32(x, "x"), Self::native_i32(y, "y")) {
                            (Ok(x), Ok(y)) => (x, y),
                            (Err(e), _) | (_, Err(e)) => {
                                return Some(Ok(ToolExecutionResult::error(e)));
                            }
                        }
                    }
                    _ => {
                        if let Some(window_id) = args.get("window_id").and_then(|v| v.as_str()) {
                            let observation = backend.observe();
                            match observation
                                .windows
                                .iter()
                                .find(|w| w.id == window_id)
                                .and_then(|w| w.bounds)
                            {
                                Some(b) => {
                                    (b.x + (b.width as i32) / 2, b.y + (b.height as i32) / 2)
                                }
                                None => {
                                    return Some(Ok(ToolExecutionResult::error(format!(
                                        "window_id '{}' has no published bounds; pass x and y",
                                        window_id
                                    ))));
                                }
                            }
                        } else {
                            return Some(Ok(ToolExecutionResult::error(format!(
                                "{action} requires x and y (or a window_id with published bounds)"
                            ))));
                        }
                    }
                };
                let button = match Self::parse_native_button(button_raw) {
                    Ok(button) => button,
                    Err(e) => return Some(Ok(ToolExecutionResult::error(e))),
                };
                let op_input = input.clone();
                let outcome =
                    tokio::task::spawn_blocking(move || op_input.click(x, y, button, count))
                        .await
                        .unwrap_or_else(|e| {
                            Err(crate::platform_linux::x11_input::InputError::Partial {
                                sent: 0,
                                message: format!("native input worker failed: {e}"),
                                uncertain: true,
                            })
                        });
                let cleanup = if outcome.is_err() {
                    Some(Self::run_native_cleanup(input.clone()).await)
                } else {
                    None
                };
                let message = format!(
                    "{} button {} at ({}, {})",
                    if count == 2 {
                        "Double-clicked"
                    } else {
                        "Clicked"
                    },
                    button_raw,
                    x,
                    y
                );
                Some(Self::native_outcome_result(action, backend, outcome, cleanup, lease, message))
            }
            "move" => {
                let x = args.get("x").and_then(|v| v.as_i64()).unwrap_or(0);
                let y = args.get("y").and_then(|v| v.as_i64()).unwrap_or(0);
                let (x, y) = match (Self::native_i32(x, "x"), Self::native_i32(y, "y")) {
                    (Ok(x), Ok(y)) => (x, y),
                    (Err(e), _) | (_, Err(e)) => return Some(Ok(ToolExecutionResult::error(e))),
                };
                let op_input = input.clone();
                let outcome = tokio::task::spawn_blocking(move || op_input.move_pointer(x, y))
                    .await
                    .unwrap_or_else(|e| {
                        Err(crate::platform_linux::x11_input::InputError::Partial {
                            sent: 0,
                            message: format!("native input worker failed: {e}"),
                            uncertain: true,
                        })
                    });
                let cleanup = if outcome.is_err() {
                    Some(Self::run_native_cleanup(input.clone()).await)
                } else {
                    None
                };
                Some(Self::native_outcome_result(
                    action,
                    backend,
                    outcome,
                    cleanup,
                    lease,
                    format!("Moved the pointer to {}, {}", x, y),
                ))
            }
            "drag" => {
                let from_x = args.get("from_x").and_then(|v| v.as_i64()).unwrap_or(0);
                let from_y = args.get("from_y").and_then(|v| v.as_i64()).unwrap_or(0);
                let to_x = args.get("to_x").and_then(|v| v.as_i64()).unwrap_or(0);
                let to_y = args.get("to_y").and_then(|v| v.as_i64()).unwrap_or(0);
                let (fx, fy) = match (
                    Self::native_i32(from_x, "from_x"),
                    Self::native_i32(from_y, "from_y"),
                ) {
                    (Ok(x), Ok(y)) => (x, y),
                    (Err(e), _) | (_, Err(e)) => return Some(Ok(ToolExecutionResult::error(e))),
                };
                let (tx, ty) =
                    match (Self::native_i32(to_x, "to_x"), Self::native_i32(to_y, "to_y")) {
                        (Ok(x), Ok(y)) => (x, y),
                        (Err(e), _) | (_, Err(e)) => {
                            return Some(Ok(ToolExecutionResult::error(e)))
                        }
                    };
                let duration_ms = args.get("duration_ms").and_then(Value::as_u64);
                let steps = args
                    .get("steps")
                    .and_then(Value::as_u64)
                    .and_then(|value| u32::try_from(value).ok());
                let op_input = input.clone();
                let outcome = tokio::task::spawn_blocking(move || {
                    op_input.drag_with_options(
                        crate::types::Point::new(fx, fy),
                        crate::types::Point::new(tx, ty),
                        duration_ms,
                        steps,
                    )
                })
                .await
                .unwrap_or_else(|e| {
                    Err(crate::platform_linux::x11_input::InputError::Partial {
                        sent: 0,
                        message: format!("native input worker failed: {e}"),
                        uncertain: true,
                    })
                });
                let cleanup = if outcome.is_err() {
                    Some(Self::run_native_cleanup(input.clone()).await)
                } else {
                    None
                };
                Some(Self::native_outcome_result(
                    action,
                    backend,
                    outcome,
                    cleanup,
                    lease,
                    format!("Dragged from ({}, {}) to ({}, {})", from_x, from_y, to_x, to_y),
                ))
            }
            "scroll" => {
                let direction_raw = args
                    .get("direction")
                    .and_then(|v| v.as_str())
                    .unwrap_or("down");
                let direction = match Self::parse_native_scroll(direction_raw) {
                    Ok(direction) => direction,
                    Err(e) => return Some(Ok(ToolExecutionResult::error(e))),
                };
                let amount_raw = args.get("amount").and_then(|v| v.as_i64()).unwrap_or(3);
                let amount = match Self::native_i32(amount_raw, "amount") {
                    Ok(amount) => amount,
                    Err(e) => return Some(Ok(ToolExecutionResult::error(e))),
                };
                let x = args.get("x").and_then(|v| v.as_i64());
                let y = args.get("y").and_then(|v| v.as_i64());
                let (x, y) = match (x, y) {
                    (Some(x), Some(y)) => {
                        match (Self::native_i32(x, "x"), Self::native_i32(y, "y")) {
                            (Ok(x), Ok(y)) => (x, y),
                            (Err(e), _) | (_, Err(e)) => {
                                return Some(Ok(ToolExecutionResult::error(e)));
                            }
                        }
                    }
                    _ => match backend.pointer_position() {
                        Ok(Some(p)) => (p.x, p.y),
                        Ok(None) => {
                            return Some(Ok(ToolExecutionResult::error(
                                "scroll requires x and y when the pointer position cannot be read"
                                    .to_string(),
                            )));
                        }
                        Err(e) => {
                            return Some(Ok(ToolExecutionResult::error(format!(
                                "scroll requires x and y (pointer read failed: {e})"
                            ))));
                        }
                    },
                };
                let op_input = input.clone();
                let outcome =
                    tokio::task::spawn_blocking(move || op_input.scroll(x, y, direction, amount))
                        .await
                        .unwrap_or_else(|e| {
                            Err(crate::platform_linux::x11_input::InputError::Partial {
                                sent: 0,
                                message: format!("native input worker failed: {e}"),
                                uncertain: true,
                            })
                        });
                let cleanup = if outcome.is_err() {
                    Some(Self::run_native_cleanup(input.clone()).await)
                } else {
                    None
                };
                Some(Self::native_outcome_result(
                    action,
                    backend,
                    outcome,
                    cleanup,
                    lease,
                    format!("Scrolled {} ({})", direction_raw, amount),
                ))
            }
            "type" => {
                let text = args
                    .get("text")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let replace = args
                    .get("replace")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let interval_ms = args.get("interval_ms").and_then(Value::as_u64);
                let op_input = input.clone();
                let op_text = text.clone();
                let outcome = tokio::task::spawn_blocking(move || {
                    op_input.type_text_with_options(&op_text, replace, interval_ms)
                })
                .await
                .unwrap_or_else(|e| {
                    Err(crate::platform_linux::x11_input::InputError::Partial {
                        sent: 0,
                        message: format!("native input worker failed: {e}"),
                        uncertain: true,
                    })
                });
                let cleanup = if outcome.is_err() {
                    Some(Self::run_native_cleanup(input.clone()).await)
                } else {
                    None
                };
                Some(Self::native_outcome_result(
                    action,
                    backend,
                    outcome,
                    cleanup,
                    lease,
                    format!("Typed text: {}", text),
                ))
            }
            "key" => {
                let keys: Vec<String> = args
                    .get("keys")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(String::from))
                            .collect()
                    })
                    .unwrap_or_default();
                let op_input = input.clone();
                let op_keys = keys.clone();
                let outcome = tokio::task::spawn_blocking(move || op_input.key_press(&op_keys))
                    .await
                    .unwrap_or_else(|e| {
                        Err(crate::platform_linux::x11_input::InputError::Partial {
                            sent: 0,
                            message: format!("native input worker failed: {e}"),
                            uncertain: true,
                        })
                    });
                let cleanup = if outcome.is_err() {
                    Some(Self::run_native_cleanup(input.clone()).await)
                } else {
                    None
                };
                Some(Self::native_outcome_result(
                    action,
                    backend,
                    outcome,
                    cleanup,
                    lease,
                    format!("Pressed keys: {}", keys.join("+")),
                ))
            }
            _ => None,
        }
    }

    async fn run_xdotool(args: &[&str]) -> crate::Result<(bool, String, String)> {
        let output =
            timeout(Duration::from_secs(10), Command::new("xdotool").args(args).output()).await;
        match output {
            Ok(Ok(out)) => {
                let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
                let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
                Ok((out.status.success(), stdout, stderr))
            }
            Ok(Err(e)) => Ok((false, String::new(), format!("xdotool spawn error: {}", e))),
            Err(_) => Ok((false, String::new(), "xdotool timed out".to_string())),
        }
    }

    async fn run_wmctrl(args: &[&str]) -> crate::Result<(bool, String, String)> {
        let output =
            timeout(Duration::from_secs(10), Command::new("wmctrl").args(args).output()).await;
        match output {
            Ok(Ok(out)) => {
                let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
                let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
                Ok((out.status.success(), stdout, stderr))
            }
            Ok(Err(e)) => Ok((false, String::new(), format!("wmctrl spawn error: {}", e))),
            Err(_) => Ok((false, String::new(), "wmctrl timed out".to_string())),
        }
    }

    /// Map a window and make it the active one.
    ///
    /// `windowminimize` is `XUnmapWindow`, so `windowmap` is its exact inverse:
    /// whatever the window manager does with `_NET_ACTIVE_WINDOW`, the window
    /// this tool minimised comes back. `windowactivate` is still attempted,
    /// because mapping alone does not raise or focus.
    async fn activate_window_id(window_id: &str) -> crate::Result<ToolExecutionResult> {
        let (mapped, _, map_err) = Self::run_xdotool(&["windowmap", window_id]).await?;
        let (activated, _, activate_err) =
            Self::run_xdotool(&["windowactivate", window_id]).await?;
        Ok(activate_outcome(window_id, mapped, activated, &map_err, &activate_err))
    }

    /// Label a legacy CLI result with `backend=legacy_cli` and the evidence
    /// its outcome supports, so a fallback is never mistaken for native X11.
    fn legacy_result(mut result: ToolExecutionResult) -> ToolExecutionResult {
        let (effect, delivery, retry, recovery) = if result.success {
            (
                ActionEffect::Unverifiable,
                DeliveryDisposition::DeliveredUnverified,
                RetryDisposition::Unsafe,
                "legacy xdotool/reported success; re-observe the screen to verify the effect",
            )
        } else {
            let uncertain = result
                .data
                .as_ref()
                .and_then(|data| data.get("emergency_release_posted"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if uncertain {
                (
                    ActionEffect::Partial,
                    DeliveryDisposition::DeliveryUncertain,
                    RetryDisposition::Unsafe,
                    "legacy xdotool failed after pressing; inspect the screen and confirm the button was released before retrying",
                )
            } else {
                (
                    ActionEffect::Refused,
                    DeliveryDisposition::NotDelivered,
                    RetryDisposition::Safe,
                    "legacy xdotool did not report a delivered action; re-observe the screen before retrying",
                )
            }
        };
        let data = result.data.get_or_insert_with(|| serde_json::json!({}));
        if let Some(object) = data.as_object_mut() {
            object
                .entry("backend".to_string())
                .or_insert_with(|| serde_json::json!("legacy_cli"));
            object.insert(
                "evidence".to_string(),
                serde_json::json!({
                    "rung": Rung::Pixel.rung_name(),
                    "effect": effect.as_str(),
                    "delivered": delivery.as_str(),
                    "retry": retry.as_str(),
                    "recovery": recovery,
                    "backend": "legacy_cli",
                }),
            );
        }
        result
    }
}

#[async_trait]
impl Tool for DesktopControlTool {
    fn name(&self) -> &str {
        "linux_x11_desktop_control"
    }

    fn description(&self) -> &str {
        "Control the Linux X11 desktop. Input and desktop observation use the native X11/XTest \
         backend, and window listing/geometry/mutations use native EWMH client messages and \
         ConfigureWindow (`backend=x11_native`, persistent connection with a held-input ledger). \
         Missing EWMH capabilities fail closed with structured refusals. The legacy \
         xdotool/wmctrl CLI (`backend=legacy_cli`) runs only when SYSCITY_LINUX_NATIVE_X11=0. \
         Supports click, type, key presses, window inspection, listing, activation, close, \
         move, resize, minimize and maximize. Input goes to the live session: it moves the real \
         pointer and types into whatever holds focus, so on a desktop someone is using, say what \
         you intend and ask before acting."
    }

    fn capabilities(&self) -> crate::platform_tools::ToolCapabilities {
        crate::platform_tools::capabilities::desktop_input(&["computer", "desktop", "x11"])
    }

    fn parameters_schema(&self) -> Value {
        create_schema(
            "Perform a desktop control action",
            serde_json::json!({
                "action": {
                    "type": "string",
                    "description": "Action to perform: inspect, click, type, key, list_windows, activate_window",
                    "enum": ["inspect", "click", "double_click", "type", "key", "scroll", "drag", "move", "list_windows", "activate_window", "close_window", "get_window_geometry", "move_window", "resize_window", "minimize_window", "maximize_window"]
                },
                "x": {
                    "type": "integer",
                    "description": "X coordinate for click"
                },
                "y": {
                    "type": "integer",
                    "description": "Y coordinate for click"
                },
                "window_id": {
                    "type": "string",
                    "description": "Window ID for click or activate"
                },
                "button": {
                    "type": "integer",
                    "description": "Mouse button (1=left, 2=middle, 3=right)",
                    "default": 1
                },
                "direction": {
                    "type": "string",
                    "description": "Scroll direction",
                    "enum": ["up", "down", "left", "right"]
                },
                "amount": {
                    "type": "integer",
                    "description": "Scroll amount (number of wheel clicks)",
                    "default": 3
                },
                "from_x": {
                    "type": "integer",
                    "description": "Start X coordinate for drag"
                },
                "from_y": {
                    "type": "integer",
                    "description": "Start Y coordinate for drag"
                },
                "to_x": {
                    "type": "integer",
                    "description": "End X coordinate for drag"
                },
                "to_y": {
                    "type": "integer",
                    "description": "End Y coordinate for drag"
                },
                "duration_ms": {
                    "type": "integer",
                    "description": "Optional drag duration in milliseconds"
                },
                "steps": {
                    "type": "integer",
                    "description": "Optional number of intermediate drag motion steps"
                },
                "text": {
                    "type": "string",
                    "description": "Text to type"
                },
                "replace": {
                    "type": "boolean",
                    "description": "Select existing text before typing"
                },
                "interval_ms": {
                    "type": "integer",
                    "description": "Delay between typed characters in milliseconds"
                },
                "keys": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Keys to press (e.g. [\"ctrl\", \"c\"])"
                },
                "name": {
                    "type": "string",
                    "description": "Window name for activate"
                },
                "width": {
                    "type": "integer",
                    "description": "Target width (resize_window)"
                },
                "height": {
                    "type": "integer",
                    "description": "Target height (resize_window)"
                }
            }),
            vec!["action"],
        )
    }

    async fn execute(
        &self,
        args: Value,
        _context: &ToolContext,
    ) -> crate::Result<ToolExecutionResult> {
        // One pointer and one focus: two conversations must not drive this
        // display at once. See `tools::target_lock`.
        let action = args
            .get("action")
            .and_then(|v| v.as_str())
            .unwrap_or("inspect");
        let is_input = Self::native_input_action(action);
        let native_backend = if crate::platform_linux::x11_capture::native_x11_enabled()
            && Self::native_action(action)
        {
            Some(LinuxNativeBackend::shared())
        } else {
            None
        };
        let (owner, generation) = match &native_backend {
            Some(backend) => (
                format!("linux-x11-tool:{}:{}", std::process::id(), backend.session_generation()),
                backend.session_generation(),
            ),
            None => (format!("linux-x11-legacy-cli:{}", std::process::id()), 0),
        };
        let mut lease = DesktopLease::acquire(owner, generation, 0).await;

        // One pointer and one focus: two conversations must not drive this
        // display at once. See `tools::target_lock`.
        info!("X11 desktop control action: {}", action);

        if let Some(backend) = &native_backend {
            if let Some(result) = self
                .try_native_x11(action, &args, backend.as_ref(), &mut lease)
                .await
            {
                if lease.from_retained && !backend.input_ready() {
                    lease.retain();
                }
                return result;
            }
        }
        if is_input && lease.from_retained {
            lease.retain();
            return Ok(ToolExecutionResult::error(format!(
                "X11 input '{action}' refused: held input cleanup is pending (input_ready=false)"
            ))
            .with_data(serde_json::json!({
                "backend": "legacy_cli",
                "action": action,
                "refusal_code": "input_not_ready",
                "reason": "held input cleanup is pending; legacy xdotool cannot verify released buttons/keys",
                "recovery": "release held input with native cleanup, re-observe the screen, then retry",
                "evidence": {
                    "rung": Rung::Pixel.rung_name(),
                    "effect": ActionEffect::Refused.as_str(),
                    "delivered": DeliveryDisposition::NotDelivered.as_str(),
                    "retry": RetryDisposition::Safe.as_str(),
                    "recovery": "release held input with native cleanup, re-observe the screen, then retry",
                    "backend": "legacy_cli",
                },
            })));
        }

        let legacy_outcome = async {
            match action {
                "inspect" => {
                    let (ok, active, err) = Self::run_xdotool(&["getactivewindow"]).await?;
                    if !ok {
                        return Ok(ToolExecutionResult::error(format!(
                            "getactivewindow failed: {}",
                            err
                        )));
                    }
                    let win_id = active.trim();

                    let (ok2, name, err2) = Self::run_xdotool(&["getwindowname", win_id]).await?;
                    let window_name = if ok2 { name } else { err2 };

                    let (ok3, pid, _) = Self::run_xdotool(&["getwindowpid", win_id]).await?;
                    let window_pid = if ok3 { pid } else { "unknown".to_string() };

                    let (ok4, geometry, _) =
                        Self::run_xdotool(&["getwindowgeometry", win_id]).await?;
                    let geo = if ok4 { geometry } else { "unknown".to_string() };

                    let output = format!(
                        "Active window:\n  ID: {}\n  Name: {}\n  PID: {}\n  Geometry: {}",
                        win_id, window_name, window_pid, geo
                    );

                    Ok(ToolExecutionResult::success(output).with_data(serde_json::json!({
                        "window_id": win_id,
                        "window_name": window_name,
                        "pid": window_pid,
                        "geometry": geo
                    })))
                }
                "click" => {
                    let x = args.get("x").and_then(|v| v.as_i64());
                    let y = args.get("y").and_then(|v| v.as_i64());
                    let button = args.get("button").and_then(|v| v.as_u64()).unwrap_or(1);
                    let window_id = args.get("window_id").and_then(|v| v.as_str());

                    if let (Some(xv), Some(yv)) = (x, y) {
                        let _ = Self::run_xdotool(&[
                            "mousemove",
                            &format!("{}", xv),
                            &format!("{}", yv),
                        ])
                        .await?;
                    } else if let Some(wid) = window_id {
                        let _ = Self::run_xdotool(&["windowfocus", wid]).await?;
                        let _ = Self::run_xdotool(&["windowactivate", wid]).await?;
                    }

                    let (ok, _, err) =
                        Self::run_xdotool(&["click", &format!("{}", button)]).await?;
                    if ok {
                        Ok(ToolExecutionResult::success(format!("Clicked button {}", button)))
                    } else {
                        Ok(ToolExecutionResult::error(format!("Click failed: {}", err)))
                    }
                }
                "type" => {
                    let text = args.get("text").and_then(|v| v.as_str()).unwrap_or("");
                    let replace = args
                        .get("replace")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let interval_ms = args.get("interval_ms").and_then(Value::as_u64);
                    if replace {
                        let (selected, _, serr) = Self::run_xdotool(&["key", "ctrl+a"]).await?;
                        if !selected {
                            return Ok(ToolExecutionResult::error(format!(
                                "Select-all before replace failed: {serr}"
                            )));
                        }
                    }
                    if text.is_empty() && replace {
                        let (ok, _, err) = Self::run_xdotool(&["key", "BackSpace"]).await?;
                        return Ok(if ok {
                            ToolExecutionResult::success("Replaced text with empty value")
                        } else {
                            ToolExecutionResult::error(format!("Clear field failed: {}", err))
                        });
                    }
                    let args_ref: Vec<String> = match interval_ms {
                        Some(ms) => vec![
                            "type".to_string(),
                            "--delay".to_string(),
                            ms.min(crate::types::MAX_TYPE_INTERVAL_MS).to_string(),
                            text.to_string(),
                        ],
                        None => vec!["type".to_string(), text.to_string()],
                    };
                    let arg_refs: Vec<&str> = args_ref.iter().map(String::as_str).collect();
                    let (ok, _, err) = Self::run_xdotool(&arg_refs).await?;
                    if ok {
                        Ok(ToolExecutionResult::success(format!("Typed text: {}", text)))
                    } else {
                        Ok(ToolExecutionResult::error(format!("Type failed: {}", err)))
                    }
                }
                "key" => {
                    let keys: Vec<String> = args
                        .get("keys")
                        .and_then(|v| v.as_array())
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|v| v.as_str().map(String::from))
                                .collect()
                        })
                        .unwrap_or_default();
                    let key_str = keys
                        .iter()
                        .map(|k| crate::evdev_key_name(k))
                        .collect::<Vec<_>>()
                        .join("+");
                    let (ok, _, err) = Self::run_xdotool(&["key", &key_str]).await?;
                    if ok {
                        Ok(ToolExecutionResult::success(format!("Pressed keys: {}", key_str)))
                    } else {
                        Ok(ToolExecutionResult::error(format!("Key press failed: {}", err)))
                    }
                }
                "double_click" => {
                    let x = args.get("x").and_then(|v| v.as_i64());
                    let y = args.get("y").and_then(|v| v.as_i64());
                    let button = args.get("button").and_then(|v| v.as_u64()).unwrap_or(1);

                    if let (Some(xv), Some(yv)) = (x, y) {
                        let _ = Self::run_xdotool(&[
                            "mousemove",
                            &format!("{}", xv),
                            &format!("{}", yv),
                        ])
                        .await?;
                    }

                    let (ok, _, err) =
                        Self::run_xdotool(&["click", "--repeat", "2", &format!("{}", button)])
                            .await?;
                    if ok {
                        Ok(ToolExecutionResult::success(format!(
                            "Double-clicked button {}",
                            button
                        )))
                    } else {
                        Ok(ToolExecutionResult::error(format!("Double-click failed: {}", err)))
                    }
                }
                "scroll" => {
                    let x = args.get("x").and_then(|v| v.as_i64());
                    let y = args.get("y").and_then(|v| v.as_i64());
                    let direction = args
                        .get("direction")
                        .and_then(|v| v.as_str())
                        .unwrap_or("down");
                    let amount = args.get("amount").and_then(|v| v.as_u64()).unwrap_or(3);

                    if let (Some(xv), Some(yv)) = (x, y) {
                        let (moved, _, merr) = Self::run_xdotool(&[
                            "mousemove",
                            &format!("{}", xv),
                            &format!("{}", yv),
                        ])
                        .await?;
                        if !moved {
                            return Ok(ToolExecutionResult::error(format!(
                                "Pointer move failed: {}",
                                merr
                            )));
                        }
                    }

                    let btn = match direction {
                        "up" => "4",
                        "down" => "5",
                        "left" => "6",
                        "right" => "7",
                        _ => "5",
                    };

                    for _ in 0..amount {
                        let (ok, _, err) = Self::run_xdotool(&["click", btn]).await?;
                        if !ok {
                            return Ok(ToolExecutionResult::error(format!(
                                "Scroll failed: {}",
                                err
                            )));
                        }
                    }

                    Ok(ToolExecutionResult::success(format!(
                        "Scrolled {} ({} clicks)",
                        direction, amount
                    )))
                }
                "drag" => {
                    let from_x = args.get("from_x").and_then(|v| v.as_i64()).unwrap_or(0);
                    let from_y = args.get("from_y").and_then(|v| v.as_i64()).unwrap_or(0);
                    let to_x = args.get("to_x").and_then(|v| v.as_i64()).unwrap_or(0);
                    let to_y = args.get("to_y").and_then(|v| v.as_i64()).unwrap_or(0);
                    let duration_ms = args.get("duration_ms").and_then(Value::as_u64);
                    let steps = args
                        .get("steps")
                        .and_then(Value::as_u64)
                        .and_then(|value| u32::try_from(value).ok());
                    Self::drag_with_options(from_x, from_y, to_x, to_y, duration_ms, steps).await
                }
                // A bare pointer move: no button goes down, so this is a hover
                // and not the first half of a click.
                "move" => {
                    let x = args.get("x").and_then(|v| v.as_i64()).unwrap_or(0);
                    let y = args.get("y").and_then(|v| v.as_i64()).unwrap_or(0);
                    let (ok, _, err) =
                        Self::run_xdotool(&["mousemove", &format!("{}", x), &format!("{}", y)])
                            .await?;
                    if ok {
                        Ok(ToolExecutionResult::success(format!(
                            "Moved the pointer to {}, {}",
                            x, y
                        )))
                    } else {
                        Ok(ToolExecutionResult::error(format!("Move failed: {}", err)))
                    }
                }
                "activate_window" => {
                    let name = args.get("name").and_then(|v| v.as_str());
                    let window_id = args.get("window_id").and_then(|v| v.as_str());

                    if let Some(wid) = window_id {
                        return Self::activate_window_id(wid).await;
                    }

                    if let Some(n) = name {
                        let (ok, wid, err) = Self::run_xdotool(&["search", "--name", n]).await?;
                        if ok && !wid.trim().is_empty() {
                            let first = wid.lines().next().unwrap_or("").trim();
                            return Self::activate_window_id(first).await;
                        }
                        return Ok(ToolExecutionResult::error(format!(
                            "Window '{}' not found: {}",
                            n, err
                        )));
                    }

                    Ok(ToolExecutionResult::error(
                        "Provide either 'name' or 'window_id'".to_string(),
                    ))
                }
                "close_window" => {
                    let name = args.get("name").and_then(|v| v.as_str());
                    let window_id = args.get("window_id").and_then(|v| v.as_str());

                    if let Some(wid) = window_id {
                        let (ok, _, err) = Self::run_xdotool(&["windowclose", wid]).await?;
                        if ok {
                            return Ok(ToolExecutionResult::success(format!(
                                "Closed window {}",
                                wid
                            )));
                        } else {
                            return Ok(ToolExecutionResult::error(format!(
                                "Close failed: {}",
                                err
                            )));
                        }
                    }

                    if let Some(n) = name {
                        let (ok, wid, err) = Self::run_xdotool(&["search", "--name", n]).await?;
                        if ok && !wid.trim().is_empty() {
                            let first = wid.lines().next().unwrap_or("").trim();
                            let (ok2, _, err2) = Self::run_xdotool(&["windowclose", first]).await?;
                            if ok2 {
                                return Ok(ToolExecutionResult::success(format!(
                                    "Closed window '{}' (id: {})",
                                    n, first
                                )));
                            } else {
                                return Ok(ToolExecutionResult::error(format!(
                                    "Close failed: {}",
                                    err2
                                )));
                            }
                        }
                        return Ok(ToolExecutionResult::error(format!(
                            "Window '{}' not found: {}",
                            n, err
                        )));
                    }

                    Ok(ToolExecutionResult::error(
                        "Provide 'name' or 'window_id' for close_window".to_string(),
                    ))
                }
                // ── Window management ──────────────────────────────────────────
                "list_windows" => {
                    // Enhanced with wmctrl for structured output
                    let mut output = String::new();
                    if let Ok((ok, list, _)) = Self::run_wmctrl(&["-l", "-p"]).await {
                        if ok && !list.trim().is_empty() {
                            output.push_str(&list);
                        }
                    }
                    if output.is_empty() {
                        let (ok, stdout, err) =
                            Self::run_xdotool(&["search", "--onlyvisible", ".*"]).await?;
                        if ok {
                            output = stdout;
                        } else {
                            return Ok(ToolExecutionResult::error(format!(
                                "List windows failed: {}",
                                err
                            )));
                        }
                    }
                    Ok(ToolExecutionResult::success(format!("Windows:\n{}", output)))
                }
                "get_window_geometry" => {
                    let name = args.get("name").and_then(|v| v.as_str());
                    if let Some(n) = name {
                        let (ok, wid, err) = Self::run_xdotool(&["search", "--name", n]).await?;
                        if ok {
                            let first = wid.lines().next().unwrap_or("").trim();
                            if !first.is_empty() {
                                let (ok2, geo, err2) =
                                    Self::run_xdotool(&["getwindowgeometry", first]).await?;
                                if ok2 {
                                    return Ok(ToolExecutionResult::success(geo));
                                } else {
                                    return Ok(ToolExecutionResult::error(format!(
                                        "Get geometry failed: {}",
                                        err2
                                    )));
                                }
                            }
                        }
                        return Ok(ToolExecutionResult::error(format!(
                            "Window '{}' not found: {}",
                            n, err
                        )));
                    }
                    Ok(ToolExecutionResult::error(
                        "Provide 'name' for get_window_geometry".to_string(),
                    ))
                }
                "move_window" => {
                    let name = args.get("name").and_then(|v| v.as_str());
                    let x = args.get("x").and_then(|v| v.as_i64());
                    let y = args.get("y").and_then(|v| v.as_i64());
                    if let (Some(n), Some(xv), Some(yv)) = (name, x, y) {
                        let (ok, wid, err) = Self::run_xdotool(&["search", "--name", n]).await?;
                        if ok {
                            let first = wid.lines().next().unwrap_or("").trim();
                            if !first.is_empty() {
                                let (ok2, _, err2) = Self::run_xdotool(&[
                                    "windowmove",
                                    first,
                                    &xv.to_string(),
                                    &yv.to_string(),
                                ])
                                .await?;
                                if ok2 {
                                    return Ok(ToolExecutionResult::success(format!(
                                        "Moved window '{}' to ({}, {})",
                                        n, xv, yv
                                    )));
                                } else {
                                    return Ok(ToolExecutionResult::error(format!(
                                        "Move failed: {}",
                                        err2
                                    )));
                                }
                            }
                        }
                        return Ok(ToolExecutionResult::error(format!(
                            "Window '{}' not found: {}",
                            n, err
                        )));
                    }
                    Ok(ToolExecutionResult::error(
                        "Provide 'name', 'x', 'y' for move_window".to_string(),
                    ))
                }
                "resize_window" => {
                    let name = args.get("name").and_then(|v| v.as_str());
                    let width = args.get("width").and_then(|v| v.as_u64());
                    let height = args.get("height").and_then(|v| v.as_u64());
                    if let (Some(n), Some(w), Some(h)) = (name, width, height) {
                        let (ok, wid, err) = Self::run_xdotool(&["search", "--name", n]).await?;
                        if ok {
                            let first = wid.lines().next().unwrap_or("").trim();
                            if !first.is_empty() {
                                let (ok2, _, err2) = Self::run_xdotool(&[
                                    "windowsize",
                                    first,
                                    &w.to_string(),
                                    &h.to_string(),
                                ])
                                .await?;
                                if ok2 {
                                    return Ok(ToolExecutionResult::success(format!(
                                        "Resized window '{}' to {}x{}",
                                        n, w, h
                                    )));
                                } else {
                                    return Ok(ToolExecutionResult::error(format!(
                                        "Resize failed: {}",
                                        err2
                                    )));
                                }
                            }
                        }
                        return Ok(ToolExecutionResult::error(format!(
                            "Window '{}' not found: {}",
                            n, err
                        )));
                    }
                    Ok(ToolExecutionResult::error(
                        "Provide 'name', 'width', 'height' for resize_window".to_string(),
                    ))
                }
                "minimize_window" => {
                    let name = args.get("name").and_then(|v| v.as_str());
                    if let Some(n) = name {
                        let (ok, wid, err) = Self::run_xdotool(&["search", "--name", n]).await?;
                        if ok {
                            let first = wid.lines().next().unwrap_or("").trim();
                            if !first.is_empty() {
                                let (ok2, _, err2) =
                                    Self::run_xdotool(&["windowminimize", first]).await?;
                                if ok2 {
                                    return Ok(ToolExecutionResult::success(format!(
                                        "Minimized window '{}'",
                                        n
                                    )));
                                } else {
                                    return Ok(ToolExecutionResult::error(format!(
                                        "Minimize failed: {}",
                                        err2
                                    )));
                                }
                            }
                        }
                        return Ok(ToolExecutionResult::error(format!(
                            "Window '{}' not found: {}",
                            n, err
                        )));
                    }
                    Ok(ToolExecutionResult::error("Provide 'name' for minimize_window".to_string()))
                }
                "maximize_window" => {
                    let name = args.get("name").and_then(|v| v.as_str());
                    if let Some(n) = name {
                        let (ok, stdout, err) = Self::run_wmctrl(&[
                            "-r",
                            n,
                            "-b",
                            "toggle,maximized_vert,maximized_horz",
                        ])
                        .await?;
                        if ok {
                            Ok(ToolExecutionResult::success(format!(
                                "Maximize toggled for '{}': {}",
                                n, stdout
                            )))
                        } else {
                            Ok(ToolExecutionResult::error(format!("Maximize failed: {}", err)))
                        }
                    } else {
                        Ok(ToolExecutionResult::error(
                            "Provide 'name' for maximize_window".to_string(),
                        ))
                    }
                }
                _ => Ok(ToolExecutionResult::error(format!("Unknown action: {}", action))),
            }
        }
        .await;
        if lease.from_retained {
            lease.retain();
        }
        legacy_outcome.map(Self::legacy_result)
    }

    fn is_available(&self, _context: &ToolContext) -> bool {
        std::env::var("DISPLAY").is_ok()
    }
}

/// Decide what a window restore reports.
///
/// Split out from [`DesktopControlTool::activate_window_id`] so that the two
/// halves can be exercised without xdotool. The distinction that matters is
/// that mapping and focusing fail independently: a window that is back on
/// screen but could not take focus is a success, because the caller's next
/// step — look at it — works. Reporting it as "Activate failed" would send the
/// caller looking for a problem it does not have.
fn activate_outcome(
    window_id: &str,
    mapped: bool,
    activated: bool,
    map_err: &str,
    activate_err: &str,
) -> ToolExecutionResult {
    match (mapped, activated) {
        (true, true) => ToolExecutionResult::success(format!("Activated window {window_id}")),
        (true, false) => ToolExecutionResult::success(format!(
            "Mapped window {window_id}, but could not focus it: {activate_err}"
        )),
        (false, true) => ToolExecutionResult::success(format!(
            "Focused window {window_id}, but could not map it: {map_err}"
        )),
        (false, false) => {
            ToolExecutionResult::error(format!("Activate failed: {map_err} / {activate_err}"))
        }
    }
}

/// Decide what a finished drag reports.
///
/// Split out from [`DesktopControlTool::drag`] so the Release Guard's three
/// outcomes can be exercised without xdotool: a clean drag, a drag whose move
/// failed but whose button was released, and a drag that may have left the
/// button held.
fn drag_outcome(
    moved: Result<(), String>,
    released: bool,
    release_err: &str,
    from_x: i64,
    from_y: i64,
    to_x: i64,
    to_y: i64,
) -> ToolExecutionResult {
    match (moved, released) {
        (Ok(()), true) => ToolExecutionResult::success(format!(
            "Dragged from ({}, {}) to ({}, {})",
            from_x, from_y, to_x, to_y
        )),
        (Err(err), true) => {
            let mut result = ToolExecutionResult::error(format!(
                "Drag failed after the button went down: {err} (released at the end point)"
            ));
            result.data = Some(serde_json::json!({ "emergency_release_posted": true }));
            result
        }
        (Ok(()), false) => ToolExecutionResult::error(format!(
            "Dragged from ({}, {}) to ({}, {}), but the button release failed: {}",
            from_x, from_y, to_x, to_y, release_err
        )),
        (Err(err), false) => ToolExecutionResult::error(format!(
            "Drag failed: {err}; the button release also failed ({release_err}) — the pointer \
             may still be held"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_desktop_control_tool_creation() {
        let tool = DesktopControlTool::new();
        assert_eq!(tool.name(), "linux_x11_desktop_control");
    }

    /// What a caller actually reads: a failure keeps its text in `error`,
    /// whether it came from the drag or from a release attempt.
    fn text(result: &ToolExecutionResult) -> String {
        format!("{}{}", result.output, result.error.clone().unwrap_or_default())
    }

    #[test]
    fn a_clean_drag_reports_success() {
        let result = drag_outcome(Ok(()), true, "", 1, 2, 3, 4);
        assert!(result.success);
        assert!(result.output.contains("Dragged from (1, 2) to (3, 4)"));
    }

    #[test]
    fn a_failed_move_still_releases_and_says_so() {
        let result = drag_outcome(Err("xdotool timed out".into()), true, "", 1, 2, 3, 4);
        assert!(!result.success);
        assert!(text(&result).contains("xdotool timed out"), "{}", text(&result));
        assert_eq!(
            result
                .data
                .as_ref()
                .and_then(|d| d.get("emergency_release_posted"))
                .and_then(|v| v.as_bool()),
            Some(true)
        );
    }

    #[test]
    fn a_failed_release_is_not_reported_as_a_clean_drag() {
        let result = drag_outcome(Ok(()), false, "mouseup timed out", 1, 2, 3, 4);
        assert!(!result.success);
        assert!(text(&result).contains("mouseup timed out"), "{}", text(&result));
        assert!(text(&result).contains("release failed"), "{}", text(&result));
    }

    #[test]
    fn a_failed_move_and_release_warns_the_button_may_be_held() {
        let result = drag_outcome(Err("move died".into()), false, "mouseup died", 0, 0, 0, 0);
        assert!(!result.success);
        assert!(text(&result).contains("may still be held"), "{}", text(&result));
    }

    /// Either half succeeding means the window is on screen.
    ///
    /// `windowmap` is a direct `XMapWindow`; `windowactivate` asks the window
    /// manager to raise it, and a window manager that raises a window also
    /// deiconifies it. So a failed map with a successful activate still puts
    /// the window back — the two are different routes to the same outcome, and
    /// requiring both would report a restored window as broken.
    #[test]
    fn either_route_back_counts_as_restored() {
        let via_focus = activate_outcome("12345", false, true, "no such window", "");
        assert!(via_focus.success, "{}", text(&via_focus));
        assert!(text(&via_focus).contains("could not map"), "{}", text(&via_focus));

        let via_map = activate_outcome("12345", true, false, "", "_NET_ACTIVE_WINDOW ignored");
        assert!(via_map.success, "{}", text(&via_map));
        assert!(text(&via_map).contains("could not focus"), "{}", text(&via_map));
    }

    /// Neither route working is the only real failure.
    #[test]
    fn both_halves_failing_names_both_reasons() {
        let result = activate_outcome("12345", false, false, "map died", "focus died");
        assert!(!result.success);
        let text = text(&result);
        assert!(text.contains("map died") && text.contains("focus died"), "{text}");
    }

    #[test]
    fn native_actions_classify_input_separately_from_observation() {
        for action in [
            "click",
            "double_click",
            "type",
            "key",
            "scroll",
            "drag",
            "move",
        ] {
            assert!(DesktopControlTool::native_input_action(action), "{action}");
            assert!(DesktopControlTool::native_action(action), "{action}");
        }
        for action in ["inspect", "list_windows", "get_window_geometry"] {
            assert!(!DesktopControlTool::native_input_action(action), "{action}");
            assert!(DesktopControlTool::native_action(action), "{action}");
        }
        for action in [
            "activate_window",
            "close_window",
            "move_window",
            "resize_window",
            "minimize_window",
            "maximize_window",
        ] {
            assert!(!DesktopControlTool::native_input_action(action), "{action}");
            assert!(DesktopControlTool::native_window_action(action), "{action}");
            assert!(DesktopControlTool::native_action(action), "{action}");
        }
    }

    #[test]
    fn window_mutation_arguments_parse_and_validate_geometry() {
        let activate = DesktopControlTool::parse_window_mutation(
            "activate_window",
            &serde_json::json!({ "window_id": "0x123" }),
        )
        .expect("window mutation");
        let (query, operation) = activate.expect("valid arguments");
        assert_eq!(query, "0x123");
        assert_eq!(operation, WindowOperation::Activate);

        let close = DesktopControlTool::parse_window_mutation(
            "close_window",
            &serde_json::json!({ "name": "Firefox" }),
        )
        .expect("window mutation")
        .expect("valid arguments");
        assert_eq!(close.0, "Firefox");
        assert_eq!(close.1, WindowOperation::Close);

        let move_win = DesktopControlTool::parse_window_mutation(
            "move_window",
            &serde_json::json!({ "name": "Firefox", "x": 10, "y": -20 }),
        )
        .expect("window mutation")
        .expect("valid arguments");
        assert_eq!(move_win.1, WindowOperation::Move { x: 10, y: -20 });

        let resize = DesktopControlTool::parse_window_mutation(
            "resize_window",
            &serde_json::json!({ "name": "Firefox", "width": 640, "height": 480 }),
        )
        .expect("window mutation")
        .expect("valid arguments");
        assert_eq!(resize.1, WindowOperation::Resize { width: 640, height: 480 });

        let missing = DesktopControlTool::parse_window_mutation(
            "move_window",
            &serde_json::json!({ "name": "Firefox" }),
        )
        .expect("window mutation")
        .expect_err("missing coordinates must be refused");
        assert!(missing.contains("x"), "{missing}");

        assert!(
            DesktopControlTool::parse_window_mutation("click", &serde_json::json!({})).is_none()
        );
    }

    #[test]
    fn unavailable_backend_window_mutations_fail_closed_with_structured_data() {
        let backend = LinuxNativeBackend::unavailable("no X server connection in unit test");
        let result = DesktopControlTool::try_native_window_mutation(
            "activate_window",
            &serde_json::json!({ "name": "Firefox" }),
            &backend,
        )
        .expect("native window action");
        assert!(!result.success);
        let data = result.data.expect("refusal must carry data");
        assert_eq!(data["backend"], BACKEND_X11_NATIVE);
        assert_eq!(data["refusal_code"], "provider_unavailable");
        assert_eq!(data["evidence"]["effect"], "refused");
        assert_eq!(data["evidence"]["delivered"], "not_delivered");
        assert_eq!(data["evidence"]["retry"], "safe");
    }

    #[tokio::test]
    async fn unavailable_backend_observation_fails_closed_with_structured_data() {
        let tool = DesktopControlTool::new();
        let backend = LinuxNativeBackend::unavailable("no X server connection in unit test");
        let mut lease = DesktopLease {
            lease: None,
            from_retained: false,
        };
        for action in ["list_windows", "get_window_geometry", "inspect"] {
            let args = if action == "get_window_geometry" {
                serde_json::json!({ "action": action, "name": "Firefox" })
            } else {
                serde_json::json!({ "action": action })
            };
            let result = tool
                .try_native_x11(action, &args, &backend, &mut lease)
                .await
                .expect("native action")
                .expect("tool result");
            assert!(!result.success, "{action}");
            let data = result.data.expect("refusal data");
            assert_eq!(data["backend"], BACKEND_X11_NATIVE, "{action}");
            assert_eq!(data["refusal_code"], "provider_unavailable", "{action}");
        }
    }

    #[tokio::test]
    async fn unavailable_backend_input_actions_fail_closed_with_structured_data() {
        let tool = DesktopControlTool::new();
        let backend = LinuxNativeBackend::unavailable("no X server connection in unit test");
        let mut lease = DesktopLease {
            lease: None,
            from_retained: false,
        };
        for (action, args) in [
            ("click", serde_json::json!({ "action": "click", "x": 10, "y": 20 })),
            ("type", serde_json::json!({ "action": "type", "text": "hello" })),
        ] {
            let result = tool
                .try_native_x11(action, &args, &backend, &mut lease)
                .await
                .expect("native action")
                .expect("tool result");
            assert!(!result.success, "{action}");
            let data = result.data.expect("refusal data");
            assert_eq!(data["backend"], BACKEND_X11_NATIVE, "{action}");
            assert_eq!(data["action"], action, "{action}");
            assert_eq!(data["refusal_code"], "provider_unavailable", "{action}");
            assert_eq!(data["evidence"]["effect"], "refused", "{action}");
            assert_eq!(data["evidence"]["delivered"], "not_delivered", "{action}");
            assert_eq!(data["evidence"]["retry"], "safe", "{action}");
        }
    }

    #[test]
    fn legacy_results_are_labelled_and_carry_evidence() {
        let success = DesktopControlTool::legacy_result(ToolExecutionResult::success("did it"));
        let data = success.data.expect("legacy success must carry data");
        assert_eq!(data["backend"], "legacy_cli");
        assert_eq!(data["evidence"]["rung"], "pixel");
        assert_eq!(data["evidence"]["effect"], "unverifiable");
        assert_eq!(data["evidence"]["delivered"], "delivered_unverified");
        assert_eq!(data["evidence"]["retry"], "unsafe");

        let failure =
            DesktopControlTool::legacy_result(ToolExecutionResult::error("xdotool failed"));
        let data = failure.data.expect("legacy error must carry data");
        assert_eq!(data["backend"], "legacy_cli");
        assert_eq!(data["evidence"]["effect"], "refused");
        assert_eq!(data["evidence"]["delivered"], "not_delivered");
        assert_eq!(data["evidence"]["retry"], "safe");
    }

    #[test]
    fn legacy_drag_failure_after_press_is_reported_as_uncertain() {
        let dragged = drag_outcome(Err("move died".into()), true, "", 1, 2, 3, 4);
        let labelled = DesktopControlTool::legacy_result(dragged);
        let data = labelled.data.expect("drag error must carry data");
        assert_eq!(data["backend"], "legacy_cli");
        assert_eq!(data["evidence"]["effect"], "partial");
        assert_eq!(data["evidence"]["delivered"], "delivery_uncertain");
        assert_eq!(data["evidence"]["retry"], "unsafe");
    }

    #[test]
    fn native_outcome_carries_evidence_and_cleanup_state() {
        let backend = LinuxNativeBackend::unavailable("no display in unit test");
        let mut lease = DesktopLease {
            lease: None,
            from_retained: false,
        };
        let delivered = DesktopControlTool::native_outcome_result(
            "click",
            &backend,
            Ok(InputOutcome {
                accepted: true,
                delivered: true,
                uncertain: false,
                events_sent: 3,
                pointer_after: Some(crate::types::Point::new(5, 6)),
            }),
            None,
            &mut lease,
            "Clicked".to_string(),
        )
        .expect("native outcome");
        assert!(delivered.success);
        let data = delivered.data.expect("data");
        assert_eq!(data["backend"], "x11_native");
        assert_eq!(data["evidence"]["effect"], "unverifiable");
        assert_eq!(data["evidence"]["delivered"], "delivered_unverified");
        assert_eq!(data["evidence"]["retry"], "unsafe");

        let failed = DesktopControlTool::native_outcome_result(
            "drag",
            &backend,
            Err(InputError::Partial {
                sent: 2,
                message: "connection dropped".to_string(),
                uncertain: true,
            }),
            Some(Err(InputError::CleanupFailed {
                message: "worker died".to_string(),
                report: Box::new(CleanupReport::default()),
            })),
            &mut lease,
            "Dragged".to_string(),
        )
        .expect("native outcome");
        assert!(!failed.success);
        let data = failed.data.expect("data");
        assert_eq!(data["evidence"]["effect"], "partial");
        assert_eq!(data["evidence"]["delivered"], "delivery_uncertain");
        assert_eq!(data["evidence"]["retry"], "unsafe");
        assert_eq!(data["uncertain"], true);
        assert_eq!(data["cleanup"]["ok"], false);
    }
}
