//! Windows Computer adapter and native runtime pieces.
//!
//! The module is compiled on every host: capture policy, geometry, input
//! batches, the held-input ledger, UIA look state and preflight evaluation
//! are pure Rust and unit-tested everywhere. Only the syscall/COM layers
//! (`win32`, the COM UIA adapter and the SendInput backend) are gated on
//! `target_os = "windows"`. Legacy PowerShell-tool behavior remains available
//! behind the explicit env switches in [`env`].

pub mod capture;
pub mod env;
pub mod input;
pub mod preflight;
pub mod root;
pub mod runtime;
pub mod uia;
pub mod uia_worker;
#[cfg(target_os = "windows")]
pub mod win32;
#[cfg(target_os = "windows")]
pub mod win32_capture;
pub mod win32_text;

use std::sync::Arc;
use std::time::Duration;

use crate::backend::{PlatformBackend, PlatformTool};
use crate::element_index::{ActionTarget, SnapshotCache};
use crate::platform_windows::capture::{CaptureError, CaptureResult};
use crate::platform_windows::env::WindowsNativeSwitches;
use crate::platform_windows::input::InputBatch;
use crate::platform_windows::runtime::NativeRuntime;
use crate::{
    ActionEffect, ActionEvidence, ActionResult, AxAction, CleanupState, ClickTarget,
    ComputerAdapter, ComputerError, DesktopAction, HitTestResult, MouseButton, ObservationBinding,
    Point, PreflightRequest, PreflightVerdict, Rect, Result, Rung, Screenshot, ScrollDirection,
    UiElement, WaitCondition,
};

/// Windows adapter backed by the native runtime by default and the legacy
/// PowerShell tools behind explicit `SYSCITY_WINDOWS_NATIVE_*=0` switches.
pub struct WindowsComputerAdapter {
    backend: Arc<dyn PlatformBackend>,
    /// Trees handed to callers, so an element id can be resolved back to the
    /// element it named. See [`crate::element_index`].
    snapshots: SnapshotCache,
    switches: WindowsNativeSwitches,
    runtime: Option<Arc<NativeRuntime>>,
}

impl WindowsComputerAdapter {
    pub fn new(backend: Arc<dyn PlatformBackend>) -> Self {
        #[cfg(target_os = "windows")]
        {
            let switches = WindowsNativeSwitches::from_env();
            let runtime = match crate::platform_windows::runtime::shared_windows_runtime() {
                Ok(runtime) => Some(runtime),
                Err(error) => {
                    tracing::warn!(
                        "Native Windows runtime unavailable: {error}; legacy or fail-closed paths \
                         apply per switch"
                    );
                    None
                }
            };
            Self::with_switches(backend, switches, runtime)
        }
        #[cfg(not(target_os = "windows"))]
        {
            // Other hosts keep the pre-plan legacy behavior; the native
            // runtime pieces remain pure and unit-testable through
            // `with_runtime`.
            Self::with_switches(backend, WindowsNativeSwitches::legacy_only(), None)
        }
    }

    /// Build an adapter around an injected runtime (tests or an explicit
    /// caller-provided native stack). Its switches govern native routing.
    pub fn with_runtime(backend: Arc<dyn PlatformBackend>, runtime: Arc<NativeRuntime>) -> Self {
        let switches = runtime.switches().clone();
        Self::with_switches(backend, switches, Some(runtime))
    }

    fn with_switches(
        backend: Arc<dyn PlatformBackend>,
        switches: WindowsNativeSwitches,
        runtime: Option<Arc<NativeRuntime>>,
    ) -> Self {
        Self {
            backend,
            snapshots: SnapshotCache::new(8),
            switches,
            runtime,
        }
    }

    fn native_runtime(&self) -> Result<&Arc<NativeRuntime>> {
        self.runtime.as_ref().ok_or_else(|| {
            ComputerError::ToolFailed(
                "native Windows runtime is unavailable; refusing to fall back while a native switch is enabled"
                    .to_string(),
            )
        })
    }

    /// Capture errors that mean the desktop environment cannot run native
    /// capture at all. A forced backend disables fallback so the operator sees
    /// that backend's failure instead of a silent switch.
    fn capture_fallback_eligible(&self, error: &CaptureError) -> bool {
        self.switches.capture_backend.is_none()
            && matches!(error, CaptureError::GeometryUnknown | CaptureError::BackendUnavailable(_))
    }

    fn capture_error(error: CaptureError) -> ComputerError {
        ComputerError::ScreenshotFailed(error.detail())
    }

    fn native_capture(
        &self,
        region: Option<Rect>,
        include_cursor: bool,
        fresh: bool,
    ) -> Result<CaptureResult> {
        self.native_runtime()?
            .capture(region, include_cursor, fresh)
            .map_err(Self::capture_error)
    }

    /// Dispatch one input action through the native SendInput batch builder.
    /// The session (or tool) preflights first; this layer refuses if cleanup
    /// blocks input and never replays an uncertain or partial outcome.
    async fn native_input_action(&self, action: DesktopAction, rung: Rung) -> Result<ActionResult> {
        let runtime = self.native_runtime()?;
        let desktop = runtime.current_desktop().map_err(Self::capture_error)?;
        let (batch, name): (std::result::Result<InputBatch, _>, &str) = match action {
            DesktopAction::Click { target, button } => {
                let resolved = self.resolve_target(&target).await?;
                let point = resolved.coordinates()?;
                (InputBatch::new().click_at(&desktop, point, button, 1), "click")
            }
            DesktopAction::DoubleClick { target, button } => {
                let resolved = self.resolve_target(&target).await?;
                let point = resolved.coordinates()?;
                (InputBatch::new().click_at(&desktop, point, button, 2), "double_click")
            }
            DesktopAction::Hover { target } => {
                let resolved = self.resolve_target(&target).await?;
                let point = resolved.coordinates()?;
                (InputBatch::new().move_pointer(&desktop, point), "hover")
            }
            DesktopAction::PointerMove { to } => {
                (InputBatch::new().move_pointer(&desktop, to), "pointer_move")
            }
            DesktopAction::Scroll { target, direction, amount } => {
                let resolved = self.resolve_target(&target).await?;
                let point = resolved.coordinates()?;
                let magnitude = amount.max(1).saturating_mul(120);
                let (delta, horizontal) = match direction {
                    ScrollDirection::Up => (magnitude, false),
                    ScrollDirection::Down => (-magnitude, false),
                    ScrollDirection::Right => (magnitude, true),
                    ScrollDirection::Left => (-magnitude, true),
                };
                (InputBatch::new().scroll_pointer(&desktop, point, delta, horizontal), "scroll")
            }
            DesktopAction::Drag { from, to, duration_ms, steps } => {
                let from_target = self.resolve_target(&from).await?;
                let to_target = self.resolve_target(&to).await?;
                let from_point = from_target.coordinates()?;
                let to_point = to_target.coordinates()?;
                (
                    InputBatch::new().drag_with_options(
                        &desktop,
                        from_point,
                        to_point,
                        MouseButton::Left,
                        duration_ms,
                        steps,
                    ),
                    "drag",
                )
            }
            DesktopAction::Type { text, replace, interval_ms, .. } => {
                (InputBatch::new().text_with_options(&text, replace, interval_ms), "type")
            }
            DesktopAction::KeyPress { keys } => {
                let batch = if keys.len() == 1 {
                    InputBatch::new().key(&keys[0])
                } else if keys.is_empty() {
                    Err(crate::platform_windows::input::InputError::UnknownKey(String::new()))
                } else {
                    InputBatch::new().hotkey(&keys.join("+"))
                };
                (batch, "key_press")
            }
            _ => {
                return Err(ComputerError::UnsupportedPlatform(
                    "not a native input action".to_string(),
                ))
            }
        };
        match batch {
            Ok(batch) => runtime.dispatch_input(rung, name, &batch),
            Err(error) => {
                let detail = format!("invalid native input batch: {error}");
                let evidence = ActionEvidence::new(rung, ActionEffect::Refused)
                    .with_delivery(crate::DeliveryDisposition::NotDelivered)
                    .with_recovery("check the coordinates, key name and text, then retry")
                    .with_native_backend("sendinput");
                let mut result = ActionResult::error(format!("refused: {detail}"));
                result.evidence = Some(evidence);
                Ok(result)
            }
        }
    }

    /// Move the pointer to a point without pressing anything.
    ///
    /// A hover and a bare move are the same gesture to the platform, so they
    /// share one path and differ only in what the result claims.
    async fn move_pointer(&self, x: i32, y: i32, hovered: bool) -> Result<ActionResult> {
        let args = serde_json::json!({ "action": "move", "x": x, "y": y });
        let result = self
            .backend
            .execute(PlatformTool::WindowsDesktopControl, args)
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

    /// Resolve a target and return only its coordinates.
    async fn resolve_click_point(&self, target: ClickTarget) -> Result<(i32, i32)> {
        let resolved = self.resolve_target(&target).await?;
        let point = resolved.coordinates()?;
        Ok((point.x, point.y))
    }

    /// Native capture with the documented legacy fallback for an unsupported
    /// environment. Returns `Ok(None)` only when the caller should run the
    /// legacy PowerShell capture; a disabled native switch, a forced backend
    /// failure or any other capture error is returned without fallback.
    fn try_screenshot(&self, region: Option<Rect>, fresh: bool) -> Result<Option<Screenshot>> {
        if !self.switches.native_capture {
            return Ok(None);
        }
        let Some(runtime) = self.runtime.as_ref() else {
            if self.switches.capture_backend.is_some() {
                return Err(ComputerError::ScreenshotFailed(
                    "native Windows runtime is unavailable while SYSCITY_WINDOWS_CAPTURE is forced"
                        .to_string(),
                ));
            }
            tracing::warn!(
                "Native Windows capture runtime unavailable; falling back to legacy PowerShell capture"
            );
            return Ok(None);
        };
        match runtime.capture(region, false, fresh) {
            Ok(captured) => Ok(Some(captured.screenshot())),
            Err(error) if self.capture_fallback_eligible(&error) => {
                tracing::warn!(
                    "Native Windows capture unavailable ({}); falling back to legacy PowerShell capture",
                    error.detail()
                );
                Ok(None)
            }
            Err(error) => Err(Self::capture_error(error)),
        }
    }

    fn native_tree_fallback_eligible(error: &ComputerError) -> bool {
        match error {
            ComputerError::NoDisplay | ComputerError::UnsupportedPlatform(_) => true,
            ComputerError::ToolFailed(message) => {
                message.contains("physical display geometry is unavailable")
            }
            _ => false,
        }
    }
}

#[async_trait::async_trait]
impl ComputerAdapter for WindowsComputerAdapter {
    async fn screenshot(&self, region: Option<Rect>) -> Result<Screenshot> {
        match self.try_screenshot(region, false)? {
            Some(screenshot) => Ok(screenshot),
            None => {
                crate::platform_common::screenshot_via_tool(
                    self.backend.as_ref(),
                    PlatformTool::WindowsScreenshot,
                    region,
                )
                .await
            }
        }
    }

    fn ime_composition(&self) -> Option<crate::types::ImeComposition> {
        #[cfg(target_os = "windows")]
        {
            if !self.switches.native_input {
                return None;
            }
            match crate::platform_windows::win32::read_ime_composition() {
                Ok(composition) => composition,
                Err(error) => {
                    tracing::debug!("[computer] IME composition readback unavailable: {error}");
                    None
                }
            }
        }
        #[cfg(not(target_os = "windows"))]
        {
            None
        }
    }

    fn native_frame_stream(&self) -> Option<tokio::sync::mpsc::Receiver<Screenshot>> {
        #[cfg(target_os = "windows")]
        {
            if !self.switches.native_capture {
                return None;
            }
            if !matches!(
                self.switches.capture_backend,
                None | Some(crate::platform_windows::capture::CaptureBackendKind::Dxgi)
            ) {
                return None;
            }
            let runtime = self.runtime.as_ref()?;
            let desktop = runtime.current_desktop().ok()?;
            match crate::platform_windows::win32_capture::start_dxgi_frame_stream(desktop) {
                Ok(rx) => Some(rx),
                Err(error) => {
                    tracing::debug!("[computer] native DXGI frame stream unavailable: {error}");
                    None
                }
            }
        }
        #[cfg(not(target_os = "windows"))]
        {
            None
        }
    }

    async fn screenshot_fresh(&self, region: Option<Rect>) -> Result<Screenshot> {
        match self.try_screenshot(region, true)? {
            Some(screenshot) => Ok(screenshot),
            None => {
                crate::platform_common::screenshot_via_tool(
                    self.backend.as_ref(),
                    PlatformTool::WindowsScreenshot,
                    region,
                )
                .await
            }
        }
    }

    async fn read_ui_tree(&self, app: Option<&str>) -> Result<Vec<UiElement>> {
        if self.switches.native_uia {
            match self.runtime.as_ref() {
                Some(runtime) => match runtime.read_tree(app, &self.snapshots).await {
                    Ok(elements) => return Ok(elements),
                    Err(error) if Self::native_tree_fallback_eligible(&error) => {
                        tracing::warn!(
                            "Native Windows UIA unavailable ({error}); falling back to legacy PowerShell accessibility"
                        );
                    }
                    Err(error) => return Err(error),
                },
                None => {
                    tracing::warn!(
                        "Native Windows UIA runtime unavailable; falling back to legacy PowerShell accessibility"
                    );
                }
            }
        }
        let args = if let Some(a) = app {
            serde_json::json!({ "app": a })
        } else {
            serde_json::json!({})
        };
        let data = crate::platform_common::accessibility_via_tool(
            self.backend.as_ref(),
            PlatformTool::WindowsAccessibility,
            args,
        )
        .await?;
        let elements = crate::parse_accessibility_elements(Some(&data));
        let app_name = data.get("app").and_then(|v| v.as_str()).map(String::from);
        // The returned ids are only resolvable because the tree is cached.
        Ok(self.snapshots.store(elements, app_name).await.roots)
    }

    async fn execute(&self, action: DesktopAction) -> Result<ActionResult> {
        match action {
            DesktopAction::Screenshot { region } => {
                if self.switches.native_capture {
                    let captured = self.native_capture(region, false, false)?;
                    let screenshot = captured.screenshot();
                    let metadata = &captured.metadata;
                    let mut data = serde_json::to_value(&screenshot).unwrap_or_default();
                    if let Some(object) = data.as_object_mut() {
                        object.insert(
                            "capture_backend".to_string(),
                            serde_json::json!(metadata.backend.as_str()),
                        );
                        object
                            .insert("capture_width".to_string(), serde_json::json!(metadata.width));
                        object.insert(
                            "capture_height".to_string(),
                            serde_json::json!(metadata.height),
                        );
                        object.insert(
                            "region".to_string(),
                            serde_json::to_value(metadata.region).unwrap_or_default(),
                        );
                        object.insert(
                            "display_id".to_string(),
                            serde_json::json!(metadata.display_id),
                        );
                        object.insert(
                            "display_scale".to_string(),
                            serde_json::json!(metadata.display_scale),
                        );
                        object
                            .insert("scale".to_string(), serde_json::json!(metadata.display_scale));
                        object.insert(
                            "cursor".to_string(),
                            serde_json::json!({
                                "included": metadata.cursor.included,
                                "position_known": metadata.cursor.position_known,
                                "x": metadata.cursor.x,
                                "y": metadata.cursor.y,
                                "visible": metadata.cursor.visible,
                            }),
                        );
                        object.insert(
                            "include_cursor".to_string(),
                            serde_json::json!(metadata.cursor.included),
                        );
                        object.insert(
                            "capture_seq".to_string(),
                            serde_json::json!(metadata.capture_seq),
                        );
                        object.insert(
                            "coordinate_space_known".to_string(),
                            serde_json::json!(metadata.coordinate_space_known),
                        );
                    }
                    return Ok(ActionResult::success("screenshot captured").with_data(data));
                }
                let ss = self.screenshot(region).await?;
                Ok(ActionResult::success("screenshot captured")
                    .with_data(serde_json::to_value(&ss).unwrap_or_default()))
            }
            DesktopAction::Click { target, button } => {
                if self.switches.native_input {
                    return self
                        .native_input_action(DesktopAction::Click { target, button }, Rung::Pixel)
                        .await;
                }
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
                    PlatformTool::WindowsDesktopControl,
                    args,
                    "desktop control not found",
                )
                .await
            }
            DesktopAction::DoubleClick { target, button } => {
                if self.switches.native_input {
                    return self
                        .native_input_action(
                            DesktopAction::DoubleClick { target, button },
                            Rung::Pixel,
                        )
                        .await;
                }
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
                    PlatformTool::WindowsDesktopControl,
                    args,
                    "desktop control not found",
                )
                .await
            }
            DesktopAction::Scroll { target, direction, amount } => {
                if self.switches.native_input {
                    return self
                        .native_input_action(
                            DesktopAction::Scroll { target, direction, amount },
                            Rung::Pixel,
                        )
                        .await;
                }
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
                    PlatformTool::WindowsDesktopControl,
                    args,
                    "desktop control not found",
                )
                .await
            }
            DesktopAction::Drag { from, to, duration_ms, steps } => {
                if self.switches.native_input {
                    return self
                        .native_input_action(
                            DesktopAction::Drag { from, to, duration_ms, steps },
                            Rung::Pixel,
                        )
                        .await;
                }
                if duration_ms.is_some() || steps.is_some() {
                    return Err(ComputerError::UnsupportedPlatform(
                        "drag duration_ms/steps require native Windows input (enable it or clear \
                         SYSCITY_WINDOWS_NATIVE_INPUT=0)"
                            .to_string(),
                    ));
                }
                let (from_x, from_y) = self.resolve_click_point(from).await?;
                let (to_x, to_y) = self.resolve_click_point(to).await?;
                let args = serde_json::json!({
                    "action": "drag", "from_x": from_x, "from_y": from_y, "to_x": to_x, "to_y": to_y,
                });
                let result = self
                    .backend
                    .execute(PlatformTool::WindowsDesktopControl, args)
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
                if self.switches.native_input {
                    return self
                        .native_input_action(DesktopAction::Hover { target }, Rung::Pixel)
                        .await;
                }
                let (x, y) = self.resolve_click_point(target).await?;
                self.move_pointer(x, y, true).await
            }
            DesktopAction::PointerMove { to } => {
                if self.switches.native_input {
                    return self
                        .native_input_action(DesktopAction::PointerMove { to }, Rung::Pixel)
                        .await;
                }
                self.move_pointer(to.x, to.y, false).await
            }
            DesktopAction::CloseWindow { title_pattern } => {
                let args = serde_json::json!({
                    "action": "close_window", "name": title_pattern,
                });
                crate::platform_common::run_action_tool(
                    self.backend.as_ref(),
                    PlatformTool::WindowsDesktopControl,
                    args,
                    "desktop control not found",
                )
                .await
            }
            DesktopAction::Type { text, replace, interval_ms, .. } => {
                if self.switches.native_input {
                    return self
                        .native_input_action(
                            DesktopAction::Type {
                                text,
                                target: None,
                                replace,
                                interval_ms,
                            },
                            Rung::Keyboard,
                        )
                        .await;
                }
                if replace || interval_ms.is_some() {
                    return Err(ComputerError::UnsupportedPlatform(
                        "type replace/interval_ms require native Windows input (enable it or clear \
                         SYSCITY_WINDOWS_NATIVE_INPUT=0)"
                            .to_string(),
                    ));
                }
                let args = serde_json::json!({ "action": "type", "text": text });
                crate::platform_common::run_action_tool(
                    self.backend.as_ref(),
                    PlatformTool::WindowsDesktopControl,
                    args,
                    "desktop control not found",
                )
                .await
            }
            DesktopAction::KeyPress { keys } => {
                if self.switches.native_input {
                    return self
                        .native_input_action(DesktopAction::KeyPress { keys }, Rung::Keyboard)
                        .await;
                }
                let args = serde_json::json!({ "action": "key", "keys": keys });
                crate::platform_common::run_action_tool(
                    self.backend.as_ref(),
                    PlatformTool::WindowsDesktopControl,
                    args,
                    "desktop control not found",
                )
                .await
            }
            DesktopAction::ClipboardGet => {
                let args = serde_json::json!({ "action": "get" });
                crate::platform_common::run_action_tool(
                    self.backend.as_ref(),
                    PlatformTool::WindowsClipboard,
                    args,
                    "clipboard tool not found",
                )
                .await
            }
            DesktopAction::ClipboardSet { text } => {
                let args = serde_json::json!({ "action": "set", "text": text });
                crate::platform_common::run_action_tool(
                    self.backend.as_ref(),
                    PlatformTool::WindowsClipboard,
                    args,
                    "clipboard tool not found",
                )
                .await
            }
            DesktopAction::LaunchApp { name, wait_for_ready, .. } => {
                let script = format!(r#"Start-Process "{}""#, name.replace('"', r#"\""#),);
                let args = serde_json::json!({ "script": script });
                self.backend
                    .execute(PlatformTool::WindowsPowershell, args)
                    .await
                    .ok_or_else(|| {
                        ComputerError::ToolFailed("powershell tool not found".to_string())
                    })?
                    .map_err(|e| ComputerError::ToolFailed(e.to_string()))?;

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
                    PlatformTool::WindowsDesktopControl,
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
                let result = self
                    .backend
                    .execute(PlatformTool::WindowsDesktopControl, args)
                    .await
                    .ok_or_else(|| {
                        ComputerError::ToolFailed("desktop control not found".to_string())
                    })?
                    .map_err(|e| ComputerError::ToolFailed(e.to_string()))?;
                if !result.success {
                    // The tool ran; what it ran said it failed. Reducing that
                    // to `success` reports an action that did not happen as one
                    // that did — the whole point of the tool's own flag.
                    return Err(ComputerError::ToolFailed(result.error.unwrap_or_else(|| {
                        "the action reported failure without a reason".to_string()
                    })));
                }
                // Emit a count, as macOS does, when the typed records parsed:
                // the raw `Windows:\n<pipe lines>` message is the old text
                // shape, and printing it *and* the typed records would show the
                // list twice — once as machine fields, once as the marked
                // lines. A count names nothing, so it cannot be mistaken for a
                // second reading.
                //
                // Only when the records are non-empty. If the parser rejected
                // every line — a format shift, a changed script — the raw text
                // is the only surviving copy of the titles, and answering
                // "Found 0 windows" would drop a list the model can see while
                // claiming there is nothing to name.
                let parsed_windows = result
                    .data
                    .as_ref()
                    .and_then(|d| d.get("windows"))
                    .and_then(|w| w.as_array())
                    .filter(|w| !w.is_empty())
                    .cloned();
                match parsed_windows {
                    Some(windows) => {
                        Ok(ActionResult::success(format!("Found {} windows", windows.len()))
                            .with_data(serde_json::json!({ "windows": windows })))
                    }
                    None => Ok(ActionResult::success(result.output)),
                }
            }
            DesktopAction::GetWindowGeometry { title_pattern } => {
                let args =
                    serde_json::json!({ "action": "get_window_geometry", "name": title_pattern });
                crate::platform_common::run_action_tool(
                    self.backend.as_ref(),
                    PlatformTool::WindowsDesktopControl,
                    args,
                    "desktop control not found",
                )
                .await
            }
            DesktopAction::MoveWindow { title_pattern, x, y } => {
                let args = serde_json::json!({ "action": "move_window", "name": title_pattern, "x": x, "y": y });
                crate::platform_common::run_action_tool(
                    self.backend.as_ref(),
                    PlatformTool::WindowsDesktopControl,
                    args,
                    "desktop control not found",
                )
                .await
            }
            DesktopAction::ResizeWindow { title_pattern, width, height } => {
                let args = serde_json::json!({ "action": "resize_window", "name": title_pattern, "width": width, "height": height });
                crate::platform_common::run_action_tool(
                    self.backend.as_ref(),
                    PlatformTool::WindowsDesktopControl,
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
                    PlatformTool::WindowsDesktopControl,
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
                    PlatformTool::WindowsDesktopControl,
                    args,
                    "desktop control not found",
                )
                .await
            }
            DesktopAction::ReadUiTree { app } => {
                let tree = self.read_ui_tree(app.as_deref()).await?;
                Ok(ActionResult::success(serde_json::to_string(&tree).unwrap_or_default()))
            }
            DesktopAction::Semantic { target, action } => {
                let resolved = ComputerAdapter::resolve_target(self, &target).await?;
                ComputerAdapter::perform_ax_action(self, &resolved, action).await
            }
        }
    }

    fn target_os(&self) -> Option<&'static str> {
        Some("windows")
    }

    fn observation_binding(&self) -> Option<ObservationBinding> {
        self.runtime
            .as_ref()
            .and_then(|runtime| runtime.observation_binding())
    }

    async fn hit_test(&self, point: Point, target: Option<&ActionTarget>) -> HitTestResult {
        match (self.switches.native_input || self.switches.native_preflight, &self.runtime) {
            (true, Some(runtime)) => runtime.hit_test_result(point, target),
            _ => HitTestResult::Unknown,
        }
    }

    async fn active_app(&self) -> Option<String> {
        match (self.switches.native_input || self.switches.native_preflight, &self.runtime) {
            (true, Some(runtime)) => runtime.foreground_app(),
            _ => None,
        }
    }

    async fn application_at(&self, point: Point) -> Option<String> {
        match (self.switches.native_input || self.switches.native_preflight, &self.runtime) {
            (true, Some(runtime)) => runtime.application_at(point),
            _ => None,
        }
    }

    fn supports_app_identity(&self) -> bool {
        self.switches.native_input || self.switches.native_preflight || self.switches.native_uia
    }

    fn active_app_identity(&self) -> Option<crate::app_scope::AppTargetIdentity> {
        match (
            self.switches.native_input
                || self.switches.native_preflight
                || self.switches.native_uia,
            &self.runtime,
        ) {
            (true, Some(runtime)) => runtime.foreground_identity(),
            _ => None,
        }
    }

    fn application_identity_at(&self, point: Point) -> Option<crate::app_scope::AppTargetIdentity> {
        match (
            self.switches.native_input
                || self.switches.native_preflight
                || self.switches.native_uia,
            &self.runtime,
        ) {
            (true, Some(runtime)) => runtime.application_identity_at(point),
            _ => None,
        }
    }

    fn target_identity(
        &self,
        target: Option<&ActionTarget>,
    ) -> Option<crate::app_scope::AppTargetIdentity> {
        match (self.switches.native_input || self.switches.native_preflight, &self.runtime) {
            (true, Some(runtime)) => runtime.target_identity(target),
            _ => None,
        }
    }

    fn target_protected(&self, target: Option<&ActionTarget>) -> bool {
        match (self.switches.native_uia || self.switches.native_preflight, &self.runtime) {
            (true, Some(runtime)) => runtime.target_is_protected(target),
            _ => false,
        }
    }

    async fn display_geometry(&self) -> Result<crate::display::DisplayGeometry> {
        if self.switches.native_input || self.switches.native_capture {
            if let Some(runtime) = &self.runtime {
                return runtime.display_geometry().map_err(Self::capture_error);
            }
        }
        Ok(crate::display::detect().await)
    }

    async fn preflight(&self, request: &PreflightRequest) -> Result<PreflightVerdict> {
        if !self.switches.native_preflight {
            return Ok(PreflightVerdict::Proceed);
        }
        match &self.runtime {
            Some(runtime) => Ok(runtime.preflight(request)),
            None => Ok(PreflightVerdict::Refused(crate::PreflightRefusal::new(
                crate::PreflightRefusalCode::BackendUnavailable,
                "native Windows runtime is unavailable; refusing to fall back while preflight \
                 is enabled",
            ))),
        }
    }

    async fn cleanup_input(&self, _binding: Option<&ObservationBinding>) -> Result<CleanupState> {
        if !self.switches.native_input {
            return Ok(CleanupState::NotNeeded);
        }
        let runtime = self.native_runtime()?;
        runtime.cleanup()?;
        Ok(runtime.cleanup_state())
    }

    fn cleanup_state(&self) -> CleanupState {
        if !self.switches.native_input {
            return CleanupState::NotNeeded;
        }
        match &self.runtime {
            Some(runtime) => runtime.cleanup_state(),
            None => CleanupState::Unknown,
        }
    }

    fn input_ready(&self) -> bool {
        if !self.switches.native_input {
            return true;
        }
        match &self.runtime {
            Some(runtime) => runtime.input_ready(),
            None => false,
        }
    }

    async fn resolve_target(&self, target: &ClickTarget) -> Result<ActionTarget> {
        self.resolve_snapshot_target(target).await
    }

    async fn perform_ax_action(
        &self,
        target: &ActionTarget,
        action: AxAction,
    ) -> Result<ActionResult> {
        if self.switches.native_uia {
            let runtime = self.native_runtime()?;
            return runtime.perform_ax_action(target, action);
        }
        self.perform_ax_action_legacy(target, action).await
    }

    async fn wait_for(&self, condition: WaitCondition, timeout: Duration) -> Result<bool> {
        crate::platform_common::wait_for_condition(self, &condition, timeout).await
    }
}

impl WindowsComputerAdapter {
    async fn resolve_snapshot_target(&self, target: &ClickTarget) -> Result<ActionTarget> {
        crate::platform_common::resolve_snapshot_target(self, &self.snapshots, target).await
    }

    async fn resolve_target(&self, target: &ClickTarget) -> Result<ActionTarget> {
        crate::platform_common::resolve_snapshot_target(self, &self.snapshots, target).await
    }

    async fn perform_ax_action_legacy(
        &self,
        target: &ActionTarget,
        action: AxAction,
    ) -> Result<ActionResult> {
        let Some(element) = target.element.as_ref() else {
            return Err(ComputerError::UnsupportedPlatform(
                "an accessibility action needs an element target".to_string(),
            ));
        };
        if element.path.is_empty() {
            return Err(ComputerError::UnsupportedPlatform(
                "element has no addressable path".to_string(),
            ));
        }

        let action_name = match &action {
            AxAction::Press => "press",
            AxAction::Focus => "focus",
            AxAction::SetValue { .. } => "set_value",
            _ => {
                return Err(ComputerError::UnsupportedPlatform(format!(
                    "legacy Windows accessibility tool cannot perform {}",
                    action.as_str()
                )))
            }
        };
        let mut args = serde_json::json!({
            "action": action_name,
            "path": element.path,
        });
        if let Some(app) = target.app.as_deref() {
            args["app"] = serde_json::json!(app);
        }
        if let AxAction::SetValue { value } = &action {
            args["value"] = serde_json::json!(value);
        }

        let result = self
            .backend
            .execute(PlatformTool::WindowsAccessibility, args)
            .await
            .ok_or_else(|| ComputerError::ToolFailed("accessibility tool not found".to_string()))?
            .map_err(|e| ComputerError::ToolFailed(e.to_string()))?;

        if result.success {
            // The UIA invoke returned without throwing, which says the request
            // reached the element — not that the element did anything. Claim
            // only what was observed.
            Ok(ActionResult::success("ok").with_evidence(
                ActionEvidence::new(Rung::AxAction, ActionEffect::Unverifiable)
                    .with_delivery(crate::DeliveryDisposition::DeliveredUnverified),
            ))
        } else {
            let message = result
                .data
                .as_ref()
                .and_then(|d| d.get("error"))
                .and_then(|v| v.as_str())
                .unwrap_or("accessibility action failed")
                .to_string();
            Err(ComputerError::ToolFailed(message))
        }
    }
}

#[async_trait::async_trait]
impl crate::platform_common::WaitHost for WindowsComputerAdapter {
    async fn window_title_matches(&self, pattern: &str) -> bool {
        let args = serde_json::json!({ "action": "list_windows" });
        if let Some(Ok(result)) = self
            .backend
            .execute(PlatformTool::WindowsDesktopControl, args)
            .await
        {
            result.output.contains(pattern)
        } else {
            false
        }
    }

    async fn process_running(&self, name: &str) -> bool {
        let script = format!(
            r#"Get-Process -Name {} -ErrorAction SilentlyContinue | Select-Object -First 1"#,
            crate::platform_common::powershell_literal(name)
        );
        let args = serde_json::json!({ "script": script });
        if let Some(Ok(result)) = self
            .backend
            .execute(PlatformTool::WindowsPowershell, args)
            .await
        {
            !result.output.trim().is_empty()
        } else {
            false
        }
    }
}

/// Factory for Windows.
pub async fn create(backend: Arc<dyn PlatformBackend>) -> Result<Box<dyn ComputerAdapter>> {
    Ok(Box::new(WindowsComputerAdapter::new(backend)))
}
