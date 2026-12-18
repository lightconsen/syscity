//! Linux Computer adapter — wraps X11, Wayland, or headless tools.

use std::sync::Arc;
use std::time::Duration;

use crate::computer::element_index::{parse_element_id, ActionTarget, ResolveError, SnapshotCache};
use crate::computer::{
    ActionResult, ClickTarget, ComputerAdapter, ComputerError, DesktopAction, MouseButton, Rect,
    Result, Screenshot, UiElement, WaitCondition,
};
use crate::tools::ToolRegistry;

// ── X11 Adapter ─────────────────────────────────────────────────────────────

pub struct X11ComputerAdapter {
    registry: Arc<ToolRegistry>,
    /// Trees handed to callers, so an element id can be resolved back to the
    /// element it named. See [`crate::computer::element_index`].
    snapshots: SnapshotCache,
}

impl X11ComputerAdapter {
    pub fn new(registry: Arc<ToolRegistry>) -> Self {
        Self {
            registry,
            snapshots: SnapshotCache::new(8),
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
        let args = if let Some(r) = region {
            serde_json::json!({
                "region": { "x": r.x, "y": r.y, "width": r.width, "height": r.height }
            })
        } else {
            serde_json::json!({})
        };

        let result = self
            .registry
            .execute("linux_x11_screenshot", args, &crate::tools::ToolContext::default())
            .await
            .ok_or_else(|| ComputerError::ToolFailed("screenshot tool not found".to_string()))?
            .map_err(|e| ComputerError::ToolFailed(e.to_string()))?;

        if !result.success {
            return Err(ComputerError::ScreenshotFailed(result.error.unwrap_or_default()));
        }

        // Both the key spelling and the size used to be guessed here, and both
        // guesses were wrong: the desktop tools emit `image_base64` and no
        // `width`, so this returned an empty 0×0 picture reported as success.
        Ok(crate::computer::platform::common::screenshot_from_tool_data(
            result.data.as_ref(),
        ))
    }

    async fn read_ui_tree(&self, app: Option<&str>) -> Result<Vec<UiElement>> {
        let args = if let Some(a) = app {
            serde_json::json!({ "app": a })
        } else {
            serde_json::json!({})
        };

        let result = self
            .registry
            .execute("linux_x11_accessibility", args, &crate::tools::ToolContext::default())
            .await
            .ok_or_else(|| ComputerError::ToolFailed("accessibility tool not found".to_string()))?
            .map_err(|e| ComputerError::ToolFailed(e.to_string()))?;

        if !result.success {
            // A pyatspi run that timed out is not a missing AT-SPI bridge:
            // the tree was too deep or the bus too slow, and a shallower read
            // may work. Reporting both alike told callers to enable an
            // accessibility bus that was already running.
            let message = result.error.clone().unwrap_or_default();
            return Err(crate::computer::accessibility_read_error(
                result.data.as_ref(),
                &message,
                false,
            ));
        }

        let elements = crate::computer::parse_accessibility_elements(result.data.as_ref());
        let app_name = result
            .data
            .as_ref()
            .and_then(|d| d.get("app"))
            .and_then(|v| v.as_str())
            .map(String::from);

        // The returned ids are only resolvable because the tree is cached.
        Ok(self.snapshots.store(elements, app_name).await.roots)
    }

    async fn execute(&self, action: DesktopAction) -> Result<ActionResult> {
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
                let result = self
                    .registry
                    .execute(
                        "linux_x11_desktop_control",
                        args,
                        &crate::tools::ToolContext::default(),
                    )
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
                Ok(ActionResult::success(result.output))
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
                let result = self
                    .registry
                    .execute(
                        "linux_x11_desktop_control",
                        args,
                        &crate::tools::ToolContext::default(),
                    )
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
                Ok(ActionResult::success(result.output))
            }
            DesktopAction::Scroll { target, direction, amount } => {
                let (x, y) = self.resolve_click_point(target).await?;
                let dir_str = match direction {
                    crate::computer::ScrollDirection::Up => "up",
                    crate::computer::ScrollDirection::Down => "down",
                    crate::computer::ScrollDirection::Left => "left",
                    crate::computer::ScrollDirection::Right => "right",
                };
                let args = serde_json::json!({
                    "action": "scroll", "x": x, "y": y, "direction": dir_str, "amount": amount,
                });
                let result = self
                    .registry
                    .execute(
                        "linux_x11_desktop_control",
                        args,
                        &crate::tools::ToolContext::default(),
                    )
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
                Ok(ActionResult::success(result.output))
            }
            DesktopAction::Drag { from, to } => {
                let (from_x, from_y) = self.resolve_click_point(from).await?;
                let (to_x, to_y) = self.resolve_click_point(to).await?;
                let args = serde_json::json!({
                    "action": "drag", "from_x": from_x, "from_y": from_y, "to_x": to_x, "to_y": to_y,
                });
                let result = self
                    .registry
                    .execute(
                        "linux_x11_desktop_control",
                        args,
                        &crate::tools::ToolContext::default(),
                    )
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
                let result = self
                    .registry
                    .execute(
                        "linux_x11_desktop_control",
                        args,
                        &crate::tools::ToolContext::default(),
                    )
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
                Ok(ActionResult::success(result.output))
            }
            DesktopAction::Type { text, .. } => {
                let args = serde_json::json!({ "action": "type", "text": text });
                let result = self
                    .registry
                    .execute(
                        "linux_x11_desktop_control",
                        args,
                        &crate::tools::ToolContext::default(),
                    )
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
                Ok(ActionResult::success(result.output))
            }
            DesktopAction::KeyPress { keys } => {
                let args = serde_json::json!({ "action": "key", "keys": keys });
                let result = self
                    .registry
                    .execute(
                        "linux_x11_desktop_control",
                        args,
                        &crate::tools::ToolContext::default(),
                    )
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
                Ok(ActionResult::success(result.output))
            }
            DesktopAction::ClipboardGet => {
                let args = serde_json::json!({ "action": "get" });
                let result = self
                    .registry
                    .execute("linux_x11_clipboard", args, &crate::tools::ToolContext::default())
                    .await
                    .ok_or_else(|| {
                        ComputerError::ToolFailed("clipboard tool not found".to_string())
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
                Ok(ActionResult::success(result.output))
            }
            DesktopAction::ClipboardSet { text } => {
                let args = serde_json::json!({ "action": "set", "text": text });
                let result = self
                    .registry
                    .execute("linux_x11_clipboard", args, &crate::tools::ToolContext::default())
                    .await
                    .ok_or_else(|| {
                        ComputerError::ToolFailed("clipboard tool not found".to_string())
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
                Ok(ActionResult::success(result.output))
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
                let result = self
                    .registry
                    .execute(
                        "linux_x11_desktop_control",
                        args,
                        &crate::tools::ToolContext::default(),
                    )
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
                Ok(ActionResult::success(result.output))
            }
            DesktopAction::Wait { milliseconds } => {
                tokio::time::sleep(Duration::from_millis(milliseconds)).await;
                Ok(ActionResult::success(format!("Waited {}ms", milliseconds)))
            }
            DesktopAction::GetSystemStatus => {
                let status = tokio::task::spawn_blocking(|| {
                    let mut monitor = crate::computer::system::SystemMonitor::new();
                    monitor.get_status()
                })
                .await
                .map_err(|e| ComputerError::Other(format!("System monitor failed: {}", e)))?;
                Ok(ActionResult::success("System status retrieved")
                    .with_data(serde_json::to_value(&status).unwrap_or_default()))
            }
            DesktopAction::ListProcesses { filter, limit } => {
                let procs = tokio::task::spawn_blocking(move || {
                    let mut monitor = crate::computer::system::SystemMonitor::new();
                    monitor.list_processes(filter.as_deref(), limit)
                })
                .await
                .map_err(|e| ComputerError::Other(format!("Process list failed: {}", e)))?;
                Ok(ActionResult::success(format!("Found {} processes", procs.len()))
                    .with_data(serde_json::to_value(&procs).unwrap_or_default()))
            }
            DesktopAction::KillProcess { pid, name, force } => {
                let killed_pid = tokio::task::spawn_blocking(move || {
                    let mut monitor = crate::computer::system::SystemMonitor::new();
                    monitor.kill_process(pid, name.as_deref(), force)
                })
                .await
                .map_err(|e| ComputerError::Other(format!("Kill failed: {}", e)))??;
                Ok(ActionResult::success(format!("Killed process {}", killed_pid)))
            }
            DesktopAction::RestartProcess { pid, name, force } => {
                let new_pid = tokio::task::spawn_blocking(move || {
                    let mut monitor = crate::computer::system::SystemMonitor::new();
                    monitor.restart_process(pid, name.as_deref(), force)
                })
                .await
                .map_err(|e| ComputerError::Other(format!("Restart failed: {}", e)))??;
                Ok(ActionResult::success(format!("Process restarted, new PID: {}", new_pid)))
            }
            DesktopAction::SetProcessPriority { pid, name, priority } => {
                let updated_pid = tokio::task::spawn_blocking(move || {
                    let mut monitor = crate::computer::system::SystemMonitor::new();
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
                    .registry
                    .execute(
                        "linux_x11_desktop_control",
                        args,
                        &crate::tools::ToolContext::default(),
                    )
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
                Ok(ActionResult::success(result.output))
            }
            DesktopAction::GetWindowGeometry { title_pattern, .. } => {
                let args =
                    serde_json::json!({ "action": "get_window_geometry", "name": title_pattern });
                let result = self
                    .registry
                    .execute(
                        "linux_x11_desktop_control",
                        args,
                        &crate::tools::ToolContext::default(),
                    )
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
                Ok(ActionResult::success(result.output))
            }
            DesktopAction::MoveWindow { title_pattern, x, y } => {
                let args = serde_json::json!({ "action": "move_window", "name": title_pattern, "x": x, "y": y });
                let result = self
                    .registry
                    .execute(
                        "linux_x11_desktop_control",
                        args,
                        &crate::tools::ToolContext::default(),
                    )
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
                Ok(ActionResult::success(result.output))
            }
            DesktopAction::ResizeWindow { title_pattern, width, height } => {
                let args = serde_json::json!({ "action": "resize_window", "name": title_pattern, "width": width, "height": height });
                let result = self
                    .registry
                    .execute(
                        "linux_x11_desktop_control",
                        args,
                        &crate::tools::ToolContext::default(),
                    )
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
                Ok(ActionResult::success(result.output))
            }
            DesktopAction::MinimizeWindow { title_pattern } => {
                let args =
                    serde_json::json!({ "action": "minimize_window", "name": title_pattern });
                let result = self
                    .registry
                    .execute(
                        "linux_x11_desktop_control",
                        args,
                        &crate::tools::ToolContext::default(),
                    )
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
                Ok(ActionResult::success(result.output))
            }
            DesktopAction::MaximizeWindow { title_pattern } => {
                let args =
                    serde_json::json!({ "action": "maximize_window", "name": title_pattern });
                let result = self
                    .registry
                    .execute(
                        "linux_x11_desktop_control",
                        args,
                        &crate::tools::ToolContext::default(),
                    )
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
                Ok(ActionResult::success(result.output))
            }
            DesktopAction::ReadUiTree { app } => {
                let tree = self.read_ui_tree(app.as_deref()).await?;
                Ok(ActionResult::success(serde_json::to_string(&tree).unwrap_or_default()))
            }
        }
    }

    async fn wait_for(&self, condition: WaitCondition, timeout: Duration) -> Result<bool> {
        let deadline = std::time::Instant::now() + timeout;
        let poll_interval = Duration::from_millis(500);

        while std::time::Instant::now() < deadline {
            let matched = match &condition {
                WaitCondition::UiTreeContains { role, label } => {
                    let tree = self.read_ui_tree(None).await?;
                    crate::computer::platform::common::ui_tree_contains(
                        &tree,
                        role,
                        label.as_deref(),
                    )
                }
                WaitCondition::WindowTitleContains { pattern } => {
                    let args = serde_json::json!({ "action": "list_windows" });
                    if let Some(Ok(result)) = self
                        .registry
                        .execute(
                            "linux_x11_desktop_control",
                            args,
                            &crate::tools::ToolContext::default(),
                        )
                        .await
                    {
                        result.output.contains(pattern)
                    } else {
                        false
                    }
                }
                WaitCondition::ProcessRunning { name } => {
                    let output = tokio::process::Command::new("pidof")
                        .arg(name)
                        .output()
                        .await;
                    match output {
                        Ok(out) => !out.stdout.is_empty(),
                        _ => false,
                    }
                }
                WaitCondition::ProcessExited { name } => {
                    crate::computer::platform::common::process_exited(name).await
                }
                WaitCondition::ScreenshotStable { max_pixel_diff, .. } => {
                    crate::computer::platform::common::screenshot_is_stable(self, *max_pixel_diff)
                        .await
                }
                WaitCondition::ProcessExited { name } => {
                    crate::computer::platform::common::process_exited(name).await
                }
                WaitCondition::ScreenshotStable { max_pixel_diff, .. } => {
                    crate::computer::platform::common::screenshot_is_stable(self, *max_pixel_diff)
                        .await
                }
                WaitCondition::FileExists { path } => {
                    tokio::fs::try_exists(path).await.unwrap_or(false)
                }
            };

            if matched {
                return Ok(true);
            }
            tokio::time::sleep(poll_interval).await;
        }
        Ok(false)
    }
}

impl X11ComputerAdapter {
    /// The registry name of the desktop-control tool this backend uses.
    fn desktop_control_tool(&self) -> &'static str {
        "linux_x11_desktop_control"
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
            .registry
            .execute(tool, args, &crate::tools::ToolContext::default())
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
        if let ClickTarget::Coordinate(p) = target {
            return Ok(ActionTarget::point(p.x, p.y));
        }

        let lazy = match target {
            ClickTarget::ElementId(id) => parse_element_id(id).is_none(),
            _ => true,
        };

        let mut resolution = self.snapshots.resolve(target).await;
        if lazy
            && matches!(resolution, Err(ResolveError::NotFound(_)) | Err(ResolveError::NoSnapshot))
        {
            self.read_ui_tree(None).await?;
            resolution = self.snapshots.resolve(target).await;
        }

        resolution.map_err(|e| e.into_computer_error())
    }
}

// ── Wayland Adapter ────────────────────────────────────────────────────────

pub struct WaylandComputerAdapter {
    registry: Arc<ToolRegistry>,
    /// Trees handed to callers, so an element id can be resolved back to the
    /// element it named.
    snapshots: SnapshotCache,
}

impl WaylandComputerAdapter {
    pub fn new(registry: Arc<ToolRegistry>) -> Self {
        Self {
            registry,
            snapshots: SnapshotCache::new(8),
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
impl ComputerAdapter for WaylandComputerAdapter {
    async fn screenshot(&self, region: Option<Rect>) -> Result<Screenshot> {
        let args = if let Some(r) = region {
            serde_json::json!({
                "region": { "x": r.x, "y": r.y, "width": r.width, "height": r.height }
            })
        } else {
            serde_json::json!({})
        };

        let result = self
            .registry
            .execute("linux_wayland_screenshot", args, &crate::tools::ToolContext::default())
            .await
            .ok_or_else(|| ComputerError::ToolFailed("screenshot tool not found".to_string()))?
            .map_err(|e| ComputerError::ToolFailed(e.to_string()))?;

        if !result.success {
            return Err(ComputerError::ScreenshotFailed(result.error.unwrap_or_default()));
        }

        // Both the key spelling and the size used to be guessed here, and both
        // guesses were wrong: the desktop tools emit `image_base64` and no
        // `width`, so this returned an empty 0×0 picture reported as success.
        Ok(crate::computer::platform::common::screenshot_from_tool_data(
            result.data.as_ref(),
        ))
    }

    async fn read_ui_tree(&self, app: Option<&str>) -> Result<Vec<UiElement>> {
        let args = if let Some(a) = app {
            serde_json::json!({ "app": a })
        } else {
            serde_json::json!({})
        };

        let result = self
            .registry
            .execute("linux_wayland_accessibility", args, &crate::tools::ToolContext::default())
            .await
            .ok_or_else(|| ComputerError::ToolFailed("accessibility tool not found".to_string()))?
            .map_err(|e| ComputerError::ToolFailed(e.to_string()))?;

        // A failed read is a failure, not an empty tree. The tool now reports
        // "could not read" rather than "nothing here", and collapsing that
        // back to `Ok(vec![])` would restore the lie one layer down: every
        // caller that reads an empty tree as "a desktop with no controls"
        // would be misled again, including the run loop's decision to fall
        // back to a screenshot.
        if !result.success {
            let message = result.error.clone().unwrap_or_default();
            return Err(crate::computer::accessibility_read_error(
                result.data.as_ref(),
                &message,
                false,
            ));
        }

        let elements = crate::computer::parse_accessibility_elements(result.data.as_ref());
        let app_name = result
            .data
            .as_ref()
            .and_then(|d| d.get("app"))
            .and_then(|v| v.as_str())
            .map(String::from);

        // The returned ids are only resolvable because the tree is cached.
        Ok(self.snapshots.store(elements, app_name).await.roots)
    }

    async fn execute(&self, action: DesktopAction) -> Result<ActionResult> {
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
                let result = self
                    .registry
                    .execute(
                        "linux_wayland_desktop_control",
                        args,
                        &crate::tools::ToolContext::default(),
                    )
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
                Ok(ActionResult::success(result.output))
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
                let result = self
                    .registry
                    .execute(
                        "linux_wayland_desktop_control",
                        args,
                        &crate::tools::ToolContext::default(),
                    )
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
                Ok(ActionResult::success(result.output))
            }
            DesktopAction::Scroll { target, direction, amount } => {
                let (x, y) = self.resolve_click_point(target).await?;
                let dir_str = match direction {
                    crate::computer::ScrollDirection::Up => "up",
                    crate::computer::ScrollDirection::Down => "down",
                    crate::computer::ScrollDirection::Left => "left",
                    crate::computer::ScrollDirection::Right => "right",
                };
                let args = serde_json::json!({
                    "action": "scroll", "x": x, "y": y, "direction": dir_str, "amount": amount,
                });
                let result = self
                    .registry
                    .execute(
                        "linux_wayland_desktop_control",
                        args,
                        &crate::tools::ToolContext::default(),
                    )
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
                Ok(ActionResult::success(result.output))
            }
            DesktopAction::Drag { from, to } => {
                let (from_x, from_y) = self.resolve_click_point(from).await?;
                let (to_x, to_y) = self.resolve_click_point(to).await?;
                let args = serde_json::json!({
                    "action": "drag", "from_x": from_x, "from_y": from_y, "to_x": to_x, "to_y": to_y,
                });
                let result = self
                    .registry
                    .execute(
                        "linux_wayland_desktop_control",
                        args,
                        &crate::tools::ToolContext::default(),
                    )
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
                let result = self
                    .registry
                    .execute(
                        "linux_wayland_desktop_control",
                        args,
                        &crate::tools::ToolContext::default(),
                    )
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
                Ok(ActionResult::success(result.output))
            }
            DesktopAction::Type { text, .. } => {
                let args = serde_json::json!({ "action": "type", "text": text });
                let result = self
                    .registry
                    .execute(
                        "linux_wayland_desktop_control",
                        args,
                        &crate::tools::ToolContext::default(),
                    )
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
                Ok(ActionResult::success(result.output))
            }
            DesktopAction::KeyPress { keys } => {
                let args = serde_json::json!({ "action": "key", "keys": keys });
                let result = self
                    .registry
                    .execute(
                        "linux_wayland_desktop_control",
                        args,
                        &crate::tools::ToolContext::default(),
                    )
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
                Ok(ActionResult::success(result.output))
            }
            DesktopAction::ClipboardGet => {
                let args = serde_json::json!({ "action": "get" });
                let result = self
                    .registry
                    .execute("linux_wayland_clipboard", args, &crate::tools::ToolContext::default())
                    .await
                    .ok_or_else(|| {
                        ComputerError::ToolFailed("clipboard tool not found".to_string())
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
                Ok(ActionResult::success(result.output))
            }
            DesktopAction::ClipboardSet { text } => {
                let args = serde_json::json!({ "action": "set", "text": text });
                let result = self
                    .registry
                    .execute("linux_wayland_clipboard", args, &crate::tools::ToolContext::default())
                    .await
                    .ok_or_else(|| {
                        ComputerError::ToolFailed("clipboard tool not found".to_string())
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
                Ok(ActionResult::success(result.output))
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
                let result = self
                    .registry
                    .execute(
                        "linux_wayland_desktop_control",
                        args,
                        &crate::tools::ToolContext::default(),
                    )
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
                Ok(ActionResult::success(result.output))
            }
            DesktopAction::Wait { milliseconds } => {
                tokio::time::sleep(Duration::from_millis(milliseconds)).await;
                Ok(ActionResult::success(format!("Waited {}ms", milliseconds)))
            }
            DesktopAction::GetSystemStatus => {
                let status = tokio::task::spawn_blocking(|| {
                    let mut monitor = crate::computer::system::SystemMonitor::new();
                    monitor.get_status()
                })
                .await
                .map_err(|e| ComputerError::Other(format!("System monitor failed: {}", e)))?;
                Ok(ActionResult::success("System status retrieved")
                    .with_data(serde_json::to_value(&status).unwrap_or_default()))
            }
            DesktopAction::ListProcesses { filter, limit } => {
                let procs = tokio::task::spawn_blocking(move || {
                    let mut monitor = crate::computer::system::SystemMonitor::new();
                    monitor.list_processes(filter.as_deref(), limit)
                })
                .await
                .map_err(|e| ComputerError::Other(format!("Process list failed: {}", e)))?;
                Ok(ActionResult::success(format!("Found {} processes", procs.len()))
                    .with_data(serde_json::to_value(&procs).unwrap_or_default()))
            }
            DesktopAction::KillProcess { pid, name, force } => {
                let killed_pid = tokio::task::spawn_blocking(move || {
                    let mut monitor = crate::computer::system::SystemMonitor::new();
                    monitor.kill_process(pid, name.as_deref(), force)
                })
                .await
                .map_err(|e| ComputerError::Other(format!("Kill failed: {}", e)))??;
                Ok(ActionResult::success(format!("Killed process {}", killed_pid)))
            }
            DesktopAction::RestartProcess { pid, name, force } => {
                let new_pid = tokio::task::spawn_blocking(move || {
                    let mut monitor = crate::computer::system::SystemMonitor::new();
                    monitor.restart_process(pid, name.as_deref(), force)
                })
                .await
                .map_err(|e| ComputerError::Other(format!("Restart failed: {}", e)))??;
                Ok(ActionResult::success(format!("Process restarted, new PID: {}", new_pid)))
            }
            DesktopAction::SetProcessPriority { pid, name, priority } => {
                let updated_pid = tokio::task::spawn_blocking(move || {
                    let mut monitor = crate::computer::system::SystemMonitor::new();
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

    async fn wait_for(&self, condition: WaitCondition, timeout: Duration) -> Result<bool> {
        let deadline = std::time::Instant::now() + timeout;
        let poll_interval = Duration::from_millis(500);

        while std::time::Instant::now() < deadline {
            let matched = match &condition {
                WaitCondition::UiTreeContains { role, label } => {
                    let tree = self.read_ui_tree(None).await?;
                    crate::computer::platform::common::ui_tree_contains(
                        &tree,
                        role,
                        label.as_deref(),
                    )
                }
                WaitCondition::WindowTitleContains { pattern } => {
                    // Wayland restricts window title introspection; fall back to
                    // checking whether a process with that name is running.
                    let output = tokio::process::Command::new("pidof")
                        .arg(pattern)
                        .output()
                        .await;
                    match output {
                        Ok(out) => !out.stdout.is_empty(),
                        _ => false,
                    }
                }
                WaitCondition::ProcessRunning { name } => {
                    let output = tokio::process::Command::new("pidof")
                        .arg(name)
                        .output()
                        .await;
                    match output {
                        Ok(out) => !out.stdout.is_empty(),
                        _ => false,
                    }
                }
                WaitCondition::FileExists { path } => {
                    tokio::fs::try_exists(path).await.unwrap_or(false)
                }
            };

            if matched {
                return Ok(true);
            }
            tokio::time::sleep(poll_interval).await;
        }
        Ok(false)
    }
}

impl WaylandComputerAdapter {
    /// The registry name of the desktop-control tool this backend uses.
    fn desktop_control_tool(&self) -> &'static str {
        "linux_wayland_desktop_control"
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
            .registry
            .execute(tool, args, &crate::tools::ToolContext::default())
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
        if let ClickTarget::Coordinate(p) = target {
            return Ok(ActionTarget::point(p.x, p.y));
        }

        let lazy = match target {
            ClickTarget::ElementId(id) => parse_element_id(id).is_none(),
            _ => true,
        };

        let mut resolution = self.snapshots.resolve(target).await;
        if lazy
            && matches!(resolution, Err(ResolveError::NotFound(_)) | Err(ResolveError::NoSnapshot))
        {
            self.read_ui_tree(None).await?;
            resolution = self.snapshots.resolve(target).await;
        }

        resolution.map_err(|e| e.into_computer_error())
    }
}

// ── Headless Adapter ───────────────────────────────────────────────────────
//
// The HeadlessComputerAdapter is now defined in `headless.rs` and re-exported
// from `computer::mod`.  This module only provides the Linux-specific factory.

// ── Factory ────────────────────────────────────────────────────────────────

/// Create the appropriate Linux adapter.
pub async fn create(registry: Arc<ToolRegistry>) -> Result<Box<dyn ComputerAdapter>> {
    if crate::computer::has_wayland() {
        Ok(Box::new(WaylandComputerAdapter::new(registry)))
    } else if crate::computer::has_x11() {
        Ok(Box::new(X11ComputerAdapter::new(registry)))
    } else {
        // No display server: actually start an Xvfb virtual display. The
        // bare constructor has `virtual_display: None`, which made every GUI
        // action fail with NoDisplay while the Xvfb implementation sat unused.
        Ok(Box::new(super::HeadlessComputerAdapter::with_xvfb().await))
    }
}
