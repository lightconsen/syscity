//! Linux Wayland desktop control tool using `ydotool` or `wtype`.

use async_trait::async_trait;
use serde_json::Value;
use tokio::process::Command;
use tokio::time::{timeout, Duration};
use tracing::info;

use crate::platform_tools::{create_schema, Tool, ToolContext, ToolExecutionResult};

/// Desktop control tool for Linux Wayland via `ydotool` / `wtype`.
///
/// Wayland's security model restricts arbitrary window manipulation,
/// so this focuses on input simulation (click, type, key) rather than
/// window introspection.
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

    async fn run_cmd(cmd: &str, args: &[&str]) -> crate::Result<(bool, String, String)> {
        let output = timeout(Duration::from_secs(10), Command::new(cmd).args(args).output()).await;
        match output {
            Ok(Ok(out)) => {
                let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
                let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
                Ok((out.status.success(), stdout, stderr))
            }
            Ok(Err(e)) => Ok((false, String::new(), format!("{} spawn error: {}", cmd, e))),
            Err(_) => Ok((false, String::new(), format!("{} timed out", cmd))),
        }
    }
}

#[async_trait]
impl Tool for DesktopControlTool {
    fn name(&self) -> &str {
        "linux_wayland_desktop_control"
    }

    fn description(&self) -> &str {
        "Control the Linux Wayland desktop using ydotool or wtype. Supports mouse click, type \
         text, and key presses. Note: Wayland restricts window introspection; window management is \
         limited compared to X11. Input goes to the live session: it moves the real pointer and \
         types into whatever holds focus, so on a desktop someone is using, say what you intend \
         and ask before acting."
    }

    fn capabilities(&self) -> crate::platform_tools::ToolCapabilities {
        crate::platform_tools::capabilities::desktop_input(&["computer", "desktop", "wayland"])
    }

    fn parameters_schema(&self) -> Value {
        create_schema(
            "Perform a desktop control action",
            serde_json::json!({
                "action": {
                    "type": "string",
                    "description": "Action: click, type, key",
                    "enum": ["click", "double_click", "type", "key", "scroll", "drag", "move", "close_window", "activate_window"]
                },
                "x": {
                    "type": "integer",
                    "description": "X coordinate for click (ydotool only)"
                },
                "y": {
                    "type": "integer",
                    "description": "Y coordinate for click (ydotool only)"
                },
                "button": {
                    "type": "integer",
                    "description": "Mouse button (1=left, 2=middle, 3=right)",
                    "default": 1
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
                "direction": {
                    "type": "string",
                    "description": "Scroll direction",
                    "enum": ["up", "down", "left", "right"]
                },
                "amount": {
                    "type": "integer",
                    "description": "Scroll amount",
                    "default": 3
                },
                "from_x": {
                    "type": "integer",
                    "description": "Start X for drag"
                },
                "from_y": {
                    "type": "integer",
                    "description": "Start Y for drag"
                },
                "to_x": {
                    "type": "integer",
                    "description": "End X for drag"
                },
                "to_y": {
                    "type": "integer",
                    "description": "End Y for drag"
                },
                "duration_ms": {
                    "type": "integer",
                    "description": "Optional drag duration in milliseconds"
                },
                "steps": {
                    "type": "integer",
                    "description": "Optional number of intermediate drag motion steps"
                },
                "name": {
                    "type": "string",
                    "description": "Window / process name for close_window"
                },
                "keys": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Keys to press (e.g. ['ctrl', 'c'] for ydotool, ['C-c'] for wtype)"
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
        let _target = crate::platform_tools::target_lock::TargetLocks::global()
            .lock_across_processes(crate::platform_tools::target_lock::DESKTOP)
            .await;
        let action = args
            .get("action")
            .and_then(|v| v.as_str())
            .unwrap_or("click");

        // Probe the session before choosing a backend: a command on PATH is
        // not evidence that the compositor accepts its events. Every refusal
        // carries the capability report so callers can see which piece is
        // missing instead of getting an opaque spawn error.
        let caps = crate::platform_linux::wayland::probe();
        let diagnostics = caps.diagnostics();
        let capability_error = |reason: String| {
            let mut result = ToolExecutionResult::error(format!(
                "Wayland capability unavailable for '{action}': {reason}. {diagnostics}"
            ));
            result = result.with_data(serde_json::json!({
                "backend": "wayland_cli",
                "capability_available": false,
                "reason": reason,
                "diagnostics": diagnostics,
                "capabilities": caps,
            }));
            result
        };

        let backend = match action {
            "click" | "double_click" | "scroll" | "drag" | "move" => match caps.require_pointer() {
                Ok(backend) => backend,
                Err(reason) => return Ok(capability_error(reason)),
            },
            "type" => match caps.require_text() {
                Ok(backend) => backend,
                Err(reason) => return Ok(capability_error(reason)),
            },
            "key" => match caps.require_keyboard() {
                Ok(backend) => backend,
                Err(reason) => return Ok(capability_error(reason)),
            },
            "activate_window" | "close_window" => {
                return Ok(capability_error(caps.window_management.reason.clone().unwrap_or_else(
                    || "window management is unavailable on generic Wayland".to_string(),
                )));
            }
            other => {
                return Ok(ToolExecutionResult::error(format!(
                    "Unknown Wayland desktop action: {other}"
                )));
            }
        };
        let tool = backend;

        info!("Wayland desktop control action: {} (via {})", action, tool);

        match action {
            "click" => {
                let x = args.get("x").and_then(|v| v.as_i64());
                let y = args.get("y").and_then(|v| v.as_i64());
                let button = args.get("button").and_then(|v| v.as_u64()).unwrap_or(1);

                if tool == "ydotool" {
                    if let (Some(xv), Some(yv)) = (x, y) {
                        let (moved, _, merr) =
                            Self::run_cmd("ydotool", &["mousemove", &format!("{}, {}", xv, yv)])
                                .await?;
                        if !moved {
                            return Ok(ToolExecutionResult::error(format!(
                                "Pointer move failed: {}",
                                merr
                            )));
                        }
                    }
                    // ydotool 1.x button codes: 0xC0 left, 0xC1 right, 0xC2 middle.
                    let btn_code = match button {
                        2 => "0xC2",
                        3 => "0xC1",
                        _ => "0xC0",
                    };
                    let (ok, _, err) = Self::run_cmd("ydotool", &["click", btn_code]).await?;
                    if ok {
                        Ok(ToolExecutionResult::success(format!("Clicked button {}", button)))
                    } else {
                        Ok(ToolExecutionResult::error(format!("Click failed: {}", err)))
                    }
                } else {
                    Ok(ToolExecutionResult::error(
                        "wtype does not support mouse clicks. Install ydotool for click support."
                            .to_string(),
                    ))
                }
            }
            "double_click" => {
                let x = args.get("x").and_then(|v| v.as_i64());
                let y = args.get("y").and_then(|v| v.as_i64());
                let button = args.get("button").and_then(|v| v.as_u64()).unwrap_or(1);

                if tool == "ydotool" {
                    if let (Some(xv), Some(yv)) = (x, y) {
                        let (moved, _, merr) =
                            Self::run_cmd("ydotool", &["mousemove", &format!("{}, {}", xv, yv)])
                                .await?;
                        if !moved {
                            return Ok(ToolExecutionResult::error(format!(
                                "Pointer move failed: {}",
                                merr
                            )));
                        }
                    }
                    let btn_code = match button {
                        2 => "0xC2",
                        3 => "0xC1",
                        _ => "0xC0",
                    };
                    // Two separate clicks: the supported spelling across
                    // ydotool versions, and both must succeed.
                    let (ok1, _, err1) = Self::run_cmd("ydotool", &["click", btn_code]).await?;
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    let (ok2, _, err2) = Self::run_cmd("ydotool", &["click", btn_code]).await?;
                    if ok1 && ok2 {
                        Ok(ToolExecutionResult::success(format!(
                            "Double-clicked button {}",
                            button
                        )))
                    } else {
                        Ok(ToolExecutionResult::error(format!(
                            "Double-click failed: {} {}",
                            err1, err2
                        )))
                    }
                } else {
                    Ok(ToolExecutionResult::error(
                        "wtype does not support mouse clicks".to_string(),
                    ))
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

                if tool == "ydotool" {
                    if let (Some(xv), Some(yv)) = (x, y) {
                        let (moved, _, merr) =
                            Self::run_cmd("ydotool", &["mousemove", &format!("{}, {}", xv, yv)])
                                .await?;
                        if !moved {
                            return Ok(ToolExecutionResult::error(format!(
                                "Pointer move failed: {}",
                                merr
                            )));
                        }
                    }
                    // Linux evdev key codes: PgUp 104, PgDn 109, Left 105,
                    // Right 106. ydotool takes press/release pairs.
                    let code = match direction {
                        "up" => 104,
                        "down" => 109,
                        "left" => 105,
                        "right" => 106,
                        _ => 109,
                    };
                    let press = format!("{code}:1");
                    let release = format!("{code}:0");
                    for _ in 0..amount {
                        let (ok, _, err) =
                            Self::run_cmd("ydotool", &["key", &press, &release]).await?;
                        if !ok {
                            return Ok(ToolExecutionResult::error(format!(
                                "Scroll failed: {}",
                                err
                            )));
                        }
                    }
                } else {
                    let wtype_key = match direction {
                        "up" => "Page_Up",
                        "down" => "Page_Down",
                        "left" => "Left",
                        "right" => "Right",
                        _ => "Page_Down",
                    };
                    for _ in 0..amount {
                        let (ok, _, err) = Self::run_cmd("wtype", &["-k", wtype_key]).await?;
                        if !ok {
                            return Ok(ToolExecutionResult::error(format!(
                                "Scroll failed: {}",
                                err
                            )));
                        }
                    }
                }

                Ok(ToolExecutionResult::success(format!("Scrolled {} ({})", direction, amount)))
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

                if tool != "ydotool" {
                    return Ok(ToolExecutionResult::error(
                        "wtype does not support drag".to_string(),
                    ));
                }
                let (moved, _, merr) =
                    Self::run_cmd("ydotool", &["mousemove", &format!("{}, {}", from_x, from_y)])
                        .await?;
                if !moved {
                    return Ok(ToolExecutionResult::error(format!(
                        "Drag failed before pressing: {}",
                        merr
                    )));
                }
                let (down, _, derr) = Self::run_cmd("ydotool", &["mousedown", "0xC0"]).await?;
                if !down {
                    return Ok(ToolExecutionResult::error(format!(
                        "Drag failed pressing the button: {}",
                        derr
                    )));
                }
                let steps = steps
                    .unwrap_or(if duration_ms.is_some() { 12 } else { 1 })
                    .clamp(1, crate::types::MAX_DRAG_STEPS);
                let step_delay = Duration::from_millis(
                    duration_ms
                        .map(|ms| ms.min(crate::types::MAX_DRAG_DURATION_MS) / u64::from(steps))
                        .unwrap_or(if steps > 1 { 10 } else { 0 }),
                );
                if duration_ms.is_none() && steps == 1 {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                let mut moved: Result<(bool, String, String), String> =
                    Ok((true, String::new(), String::new()));
                for step in 1..=steps {
                    let progress = f64::from(step) / f64::from(steps);
                    let x = from_x + ((to_x - from_x) as f64 * progress).round() as i64;
                    let y = from_y + ((to_y - from_y) as f64 * progress).round() as i64;
                    moved = Self::run_cmd("ydotool", &["mousemove", &format!("{}, {}", x, y)])
                        .await
                        .map_err(|e| e.to_string());
                    if !matches!(moved, Ok((true, _, _))) {
                        break;
                    }
                    if !step_delay.is_zero() {
                        tokio::time::sleep(step_delay).await;
                    }
                }
                // Release Guard: whatever the move did, the button must come up.
                let released = Self::run_cmd("ydotool", &["mouseup", "0xC0"]).await;
                match (moved, released) {
                    (Ok((true, _, _)), Ok((true, _, _))) => Ok(ToolExecutionResult::success(
                        format!("Dragged from ({}, {}) to ({}, {})", from_x, from_y, to_x, to_y),
                    )),
                    (m, r) => {
                        let detail = format!("move={:?}, release={:?}", m, r);
                        Ok(ToolExecutionResult::error(format!(
                            "Wayland drag did not complete ({detail}); the button release was \
                             attempted{}",
                            if matches!(r, Ok((false, _, _))) {
                                " but failed — a button may still be held"
                            } else {
                                ""
                            }
                        )))
                    }
                }
            }
            "move" => {
                let Some(x) = args.get("x").and_then(|v| v.as_i64()) else {
                    return Ok(ToolExecutionResult::error("move requires integer x".to_string()));
                };
                let Some(y) = args.get("y").and_then(|v| v.as_i64()) else {
                    return Ok(ToolExecutionResult::error("move requires integer y".to_string()));
                };
                if tool != "ydotool" {
                    return Ok(ToolExecutionResult::error(
                        "wtype does not support moving the pointer; install ydotool".to_string(),
                    ));
                }
                let (ok, _, err) =
                    Self::run_cmd("ydotool", &["mousemove", &format!("{}, {}", x, y)]).await?;
                if ok {
                    Ok(ToolExecutionResult::success(format!("Moved the pointer to ({}, {})", x, y)))
                } else {
                    Ok(ToolExecutionResult::error(format!("Pointer move failed: {}", err)))
                }
            }
            "close_window" => {
                Ok(capability_error(caps.window_management.reason.clone().unwrap_or_else(|| {
                    "window management is unavailable on generic Wayland".to_string()
                })))
            }
            "activate_window" => {
                // No synthetic Alt+Tab cycling: it is not window activation,
                // can land in any focused client, and cannot report which
                // window it reached. Generic Wayland has no cross-client
                // window-management protocol; report the capability gap.
                Ok(capability_error(
                    "generic Wayland has no window activation protocol (wlrctl is only usable on \
                     compositors that implement its private protocol, which this probe cannot \
                     prove); synthetic Alt+Tab is refused"
                        .to_string(),
                ))
            }
            "type" => {
                let text = args.get("text").and_then(|v| v.as_str()).unwrap_or("");
                let replace = args
                    .get("replace")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let interval_ms = args.get("interval_ms").and_then(Value::as_u64);
                if replace {
                    let (selected, _, serr) = if tool == "ydotool" {
                        Self::run_cmd("ydotool", &["key", "ctrl a"]).await?
                    } else {
                        Self::run_cmd("wtype", &["C-a"]).await?
                    };
                    if !selected {
                        return Ok(ToolExecutionResult::error(format!(
                            "Select-all before replace failed: {}",
                            serr
                        )));
                    }
                    if text.is_empty() {
                        let (ok, _, err) = if tool == "ydotool" {
                            Self::run_cmd("ydotool", &["key", "BackSpace"]).await?
                        } else {
                            Self::run_cmd("wtype", &["BackSpace"]).await?
                        };
                        return Ok(if ok {
                            ToolExecutionResult::success("Replaced text with empty value")
                        } else {
                            ToolExecutionResult::error(format!("Clear field failed: {}", err))
                        });
                    }
                }
                let interval = Duration::from_millis(
                    interval_ms
                        .unwrap_or(0)
                        .min(crate::types::MAX_TYPE_INTERVAL_MS),
                );
                if interval.is_zero() {
                    let (ok, _, err) = if tool == "ydotool" {
                        Self::run_cmd("ydotool", &["type", text]).await?
                    } else {
                        Self::run_cmd("wtype", &[text]).await?
                    };
                    if ok {
                        Ok(ToolExecutionResult::success(format!("Typed: {}", text)))
                    } else {
                        Ok(ToolExecutionResult::error(format!("Type failed: {}", err)))
                    }
                } else {
                    let total = text.chars().count();
                    for (index, ch) in text.chars().enumerate() {
                        let piece = ch.to_string();
                        let (ok, _, err) = if tool == "ydotool" {
                            Self::run_cmd("ydotool", &["type", &piece]).await?
                        } else {
                            Self::run_cmd("wtype", &[&piece]).await?
                        };
                        if !ok {
                            return Ok(ToolExecutionResult::error(format!("Type failed: {}", err)));
                        }
                        if index + 1 < total {
                            tokio::time::sleep(interval).await;
                        }
                    }
                    Ok(ToolExecutionResult::success(format!("Typed: {}", text)))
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

                if tool == "ydotool" {
                    let key_str = keys
                        .iter()
                        .map(|k| crate::evdev_key_name(k))
                        .collect::<Vec<_>>()
                        .join(" ");
                    let (ok, _, err) = Self::run_cmd("ydotool", &["key", &key_str]).await?;
                    if ok {
                        Ok(ToolExecutionResult::success(format!("Pressed: {}", key_str)))
                    } else {
                        Ok(ToolExecutionResult::error(format!("Key press failed: {}", err)))
                    }
                } else {
                    // wtype uses modifier+key format like "C-c" for ctrl+c
                    let key_str = if keys.len() > 1 {
                        // Convert ["ctrl", "c"] -> "C-c"
                        let modifiers: Vec<&str> = keys[..keys.len() - 1]
                            .iter()
                            .map(|k| match k.as_str() {
                                "ctrl" | "control" => "C",
                                "alt" => "M",
                                "shift" => "S",
                                "super" | "win" | "command" => "W",
                                _ => k.as_str(),
                            })
                            .collect();
                        let last = keys.last().map(|s| s.as_str()).unwrap_or("");
                        format!("{}-{}", modifiers.join(""), last)
                    } else {
                        keys.join("")
                    };
                    let (ok, _, err) = Self::run_cmd("wtype", &[&key_str]).await?;
                    if ok {
                        Ok(ToolExecutionResult::success(format!("Pressed: {}", key_str)))
                    } else {
                        Ok(ToolExecutionResult::error(format!("Key press failed: {}", err)))
                    }
                }
            }
            _ => Ok(ToolExecutionResult::error(format!(
                "Unknown action: {}. Use click, type, or key.",
                action
            ))),
        }
    }

    fn is_available(&self, _context: &ToolContext) -> bool {
        std::env::var("WAYLAND_DISPLAY").is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_desktop_control_tool_creation() {
        let tool = DesktopControlTool::new();
        assert_eq!(tool.name(), "linux_wayland_desktop_control");
    }
}
