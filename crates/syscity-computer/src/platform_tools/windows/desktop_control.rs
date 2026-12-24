//! Windows desktop control tool: native SendInput for pointer and keyboard
//! actions and native Win32 for window inspection/management by default;
//! legacy PowerShell + .NET SendKeys / `mouse_event` / `Get-Process` paths
//! only behind the explicit rollback switches.

use async_trait::async_trait;
use serde_json::Value;
use tokio::process::Command;
use tokio::time::{timeout, Duration};
use tracing::info;

#[cfg(any(target_os = "windows", test))]
use crate::platform_windows::capture::VirtualDesktop;
#[cfg(any(target_os = "windows", test))]
use crate::platform_windows::input::InputBatch;
#[cfg(any(target_os = "windows", test))]
use crate::{
    ActionEffect, ActionEvidence, ActionResult, DeliveryDisposition, MouseButton, Point,
    PreflightRefusal, Rung,
};

use crate::platform_tools::{create_schema, Tool, ToolContext, ToolExecutionResult};

/// A validated native input plan for one tool action.
///
/// Pure data: the tool turns the legacy JSON arguments into a native
/// `InputBatch` before touching the desktop, so invalid coordinates, keys,
/// empty text and unknown scroll directions are refused without sending any
/// event.
#[cfg(any(target_os = "windows", test))]
#[derive(Debug)]
struct NativeInputPlan {
    action: &'static str,
    semantic_action: &'static str,
    rung: Rung,
    batch: InputBatch,
    point: Option<Point>,
    success_message: String,
    error_prefix: &'static str,
    detail: Value,
}

/// A validated native window-management command.
///
/// Planning is pure and host-tested: missing arguments preserve the exact
/// legacy messages, and out-of-range coordinates/dimensions fail before any
/// Win32 call.
#[cfg(any(target_os = "windows", test))]
#[derive(Debug, Clone, PartialEq, Eq)]
enum NativeWindowCommand {
    Inspect,
    List,
    Activate(String),
    Close(String),
    Geometry(String),
    Move {
        name: String,
        x: i32,
        y: i32,
    },
    Resize {
        name: String,
        width: i32,
        height: i32,
    },
    Minimize(String),
    Maximize(String),
}

#[cfg(any(target_os = "windows", test))]
impl NativeWindowCommand {
    fn failure_prefix(&self) -> &'static str {
        match self {
            Self::Inspect => "Inspect failed",
            Self::List => "List windows failed",
            Self::Activate(_) => "Activate failed",
            Self::Close(_) => "Close failed",
            Self::Geometry(_) => "Get geometry failed",
            Self::Move { .. } => "Move window failed",
            Self::Resize { .. } => "Resize window failed",
            Self::Minimize(_) => "Minimize failed",
            Self::Maximize(_) => "Maximize failed",
        }
    }
}

/// Desktop control tool for Windows.
///
/// Pointer and keyboard actions (`click`, `double_click`, `move`, `scroll`,
/// `drag`, `type`, `key`) go through the native `SendInput` runtime, with
/// held-input cleanup and preflight. Window management (`inspect`,
/// `list_windows`, activate/close/geometry/move/resize/minimize/maximize)
/// goes through native Win32 with window-identity checks; the legacy
/// PowerShell paths remain behind `SYSCITY_WINDOWS_NATIVE_WINDOW_MGMT=0`.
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

    /// PowerShell that enumerates every titled window, with state via P/Invoke.
    ///
    /// One line per window, seven `|||`-separated fields:
    /// `hwnd|||title|||pid|||left,top,width,height|||focused|||iconic|||zoomed`.
    /// The title has its `|` stripped so it can never introduce a separator.
    ///
    /// The parentheses around each state conditional are load-bearing, not
    /// decoration. C# binds `?:` looser than `+`, so `IsIconic(hWnd) ? "1" :
    /// "0" + "|||"` parses as `IsIconic(hWnd) ? "1" : ("0" + "|||")`: a
    /// *minimised* window would emit a bare `1` with no separator and the
    /// zoomed field would glue onto it, corrupting exactly the line this list
    /// exists to produce.
    fn build_list_windows_script() -> &'static str {
        r#"
Add-Type @"
using System; using System.Runtime.InteropServices;
using System.Text;
public class WinAPI {
    [DllImport("user32.dll")] public static extern bool EnumWindows(EnumWindowsProc lpEnumFunc, IntPtr lParam);
    [DllImport("user32.dll")] public static extern int GetWindowText(IntPtr hWnd, StringBuilder lpString, int nMaxCount);
    [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr hWnd, out uint lpdwProcessId);
    [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr hWnd, out RECT lpRect);
    [DllImport("user32.dll")] public static extern bool IsIconic(IntPtr hWnd);
    [DllImport("user32.dll")] public static extern bool IsZoomed(IntPtr hWnd);
    [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
    public delegate bool EnumWindowsProc(IntPtr hWnd, IntPtr lParam);
    public struct RECT { public int Left; public int Top; public int Right; public int Bottom; }
    public static string EnumAll() {
        System.Text.StringBuilder sb = new System.Text.StringBuilder();
        IntPtr fg = GetForegroundWindow();
        EnumWindows((hWnd, _) => {
            System.Text.StringBuilder title = new System.Text.StringBuilder(256);
            GetWindowText(hWnd, title, 256);
            if (title.Length > 0) {
                GetWindowThreadProcessId(hWnd, out uint pid);
                RECT r; GetWindowRect(hWnd, out r);
                sb.Append(hWnd.ToInt64().ToString() + "|||");
                sb.Append(title.ToString().Replace("|","") + "|||");
                sb.Append(pid.ToString() + "|||");
                sb.Append(r.Left + "," + r.Top + "," + (r.Right - r.Left) + "," + (r.Bottom - r.Top) + "|||");
                sb.Append((hWnd == fg ? "1" : "0") + "|||");
                sb.Append((IsIconic(hWnd) ? "1" : "0") + "|||");
                sb.Append(IsZoomed(hWnd) ? "1" : "0");
                sb.AppendLine();
            }
            return true;
        }, IntPtr.Zero);
        return sb.ToString().Trim();
    }
}
"@
[WinAPI]::EnumAll()
"#
    }

    /// PowerShell for a mouse drag, with a Release Guard.
    ///
    /// The button goes down at the start and only comes up at the end. A
    /// failure in between — the move raising, the process dying — leaves the
    /// system with the left button held, and every later click in every app
    /// arrives as part of the drag. The `catch` posts the release whatever
    /// happened, and the output says which path ran so a caller is never told
    /// a clean "dragged" for a drag that stranded the button.
    fn build_drag_script(from_x: i64, from_y: i64, to_x: i64, to_y: i64) -> String {
        format!(
            r#"
Add-Type -AssemblyName System.Windows.Forms
Add-Type @"
using System; using System.Runtime.InteropServices;
public class Click {{ [DllImport("user32.dll")] public static extern void mouse_event(uint dwFlags, uint dx, uint dy, uint dwData, int dwExtraInfo); }}
"@
$ErrorActionPreference = 'Stop'
try {{
    [System.Windows.Forms.Cursor]::Position = New-Object System.Drawing.Point({from_x}, {from_y})
    Start-Sleep -Milliseconds 100
    [Click]::mouse_event(0x02, 0, 0, 0, 0)
    Start-Sleep -Milliseconds 100
    [System.Windows.Forms.Cursor]::Position = New-Object System.Drawing.Point({to_x}, {to_y})
    [Click]::mouse_event(0x04, 0, 0, 0, 0)
    Write-Output "dragged"
}} catch {{
    try {{
        [Click]::mouse_event(0x04, 0, 0, 0, 0)
        Write-Output ("emergency-release: " + $_)
    }} catch {{
        Write-Output ("release-failed: " + $_)
    }}
}}
"#
        )
    }

    #[cfg(any(target_os = "windows", test))]
    fn integer_arg(args: &Value, name: &str, default: i64) -> std::result::Result<i64, String> {
        match args.get(name) {
            None | Some(Value::Null) => Ok(default),
            Some(value) => value
                .as_i64()
                .ok_or_else(|| format!("argument '{name}' must be an integer")),
        }
    }

    #[cfg(any(target_os = "windows", test))]
    fn coordinate_arg(args: &Value, name: &str) -> std::result::Result<i32, String> {
        let raw = Self::integer_arg(args, name, 0)?;
        i32::try_from(raw).map_err(|_| {
            format!("argument '{name}' value {raw} is outside the 32-bit coordinate range")
        })
    }

    #[cfg(any(target_os = "windows", test))]
    fn button_arg(args: &Value) -> std::result::Result<MouseButton, String> {
        // Legacy numbering: 3 right, 2 middle, everything else left.
        let raw = Self::integer_arg(args, "button", 1)?;
        Ok(match raw {
            3 => MouseButton::Right,
            2 => MouseButton::Middle,
            _ => MouseButton::Left,
        })
    }

    #[cfg(any(target_os = "windows", test))]
    fn button_name(button: MouseButton) -> &'static str {
        match button {
            MouseButton::Left => "left",
            MouseButton::Middle => "middle",
            MouseButton::Right => "right",
        }
    }

    #[cfg(any(target_os = "windows", test))]
    fn native_error_prefix(action: &str) -> &'static str {
        match action {
            "click" => "Click failed",
            "double_click" => "Double-click failed",
            "move" => "Move failed",
            "scroll" => "Scroll failed",
            "drag" => "Drag failed",
            "type" => "Type failed",
            "key" => "Key press failed",
            _ => "Desktop input failed",
        }
    }

    /// Translate the legacy desktop-control arguments into one native input
    /// batch.
    ///
    /// The mapping is pure so the macOS/Linux test runs cover what used to be
    /// PowerShell-only behavior: button numbering, signed/negative coordinates
    /// on a multi-display desktop, wheel direction and amount, drag order,
    /// literal Unicode text and key/hotkey expansion.
    #[cfg(any(target_os = "windows", test))]
    fn native_input_plan(
        action: &str,
        args: &Value,
        desktop: &VirtualDesktop,
    ) -> std::result::Result<NativeInputPlan, String> {
        let invalid_batch = |error: crate::platform_windows::input::InputError| {
            format!("invalid native input batch: {error}")
        };
        match action {
            "click" | "double_click" => {
                let x = Self::coordinate_arg(args, "x")?;
                let y = Self::coordinate_arg(args, "y")?;
                let button = Self::button_arg(args)?;
                let count = if action == "double_click" { 2 } else { 1 };
                let point = Point::new(x, y);
                let batch = InputBatch::new()
                    .click_at(desktop, point, button, count)
                    .map_err(invalid_batch)?;
                let (success_message, error_prefix, semantic) = if action == "double_click" {
                    (
                        format!("Double-clicked at {}, {}", x, y),
                        "Double-click failed",
                        "double_click",
                    )
                } else {
                    (format!("Clicked at {}, {}", x, y), "Click failed", "click")
                };
                Ok(NativeInputPlan {
                    action: if action == "double_click" {
                        "double_click"
                    } else {
                        "click"
                    },
                    semantic_action: semantic,
                    rung: Rung::Pixel,
                    batch,
                    point: Some(point),
                    success_message,
                    error_prefix,
                    detail: serde_json::json!({
                        "x": x,
                        "y": y,
                        "button": Self::button_name(button),
                        "count": count,
                    }),
                })
            }
            "move" => {
                let x = Self::coordinate_arg(args, "x")?;
                let y = Self::coordinate_arg(args, "y")?;
                let point = Point::new(x, y);
                let batch = InputBatch::new()
                    .move_pointer(desktop, point)
                    .map_err(invalid_batch)?;
                Ok(NativeInputPlan {
                    action: "move",
                    semantic_action: "pointer_move",
                    rung: Rung::Pixel,
                    batch,
                    point: Some(point),
                    success_message: format!("Moved the pointer to {}, {}", x, y),
                    error_prefix: "Move failed",
                    detail: serde_json::json!({ "x": x, "y": y }),
                })
            }
            "scroll" => {
                let x = Self::coordinate_arg(args, "x")?;
                let y = Self::coordinate_arg(args, "y")?;
                let direction = match args.get("direction") {
                    None | Some(Value::Null) => "down",
                    Some(value) => value
                        .as_str()
                        .ok_or_else(|| "argument 'direction' must be a string".to_string())?,
                };
                let (horizontal, positive) = match direction {
                    "up" => (false, true),
                    "down" => (false, false),
                    "left" => (true, false),
                    "right" => (true, true),
                    other => {
                        return Err(format!(
                            "Unknown scroll direction '{other}'; expected up/down/left/right"
                        ));
                    }
                };
                let amount = match args.get("amount") {
                    None | Some(Value::Null) => 3u64,
                    Some(value) => value.as_u64().ok_or_else(|| {
                        "argument 'amount' must be a non-negative integer".to_string()
                    })?,
                };
                let amount_i64 = i64::try_from(amount)
                    .map_err(|_| "argument 'amount' is too large".to_string())?;
                let wheel = amount_i64
                    .checked_mul(120)
                    .and_then(|value| i32::try_from(value).ok())
                    .ok_or_else(|| {
                        format!("argument 'amount' {amount} is too large for a wheel delta")
                    })?;
                let delta = if positive { wheel } else { -wheel };
                let point = Point::new(x, y);
                let batch = InputBatch::new()
                    .scroll_pointer(desktop, point, delta, horizontal)
                    .map_err(invalid_batch)?;
                Ok(NativeInputPlan {
                    action: "scroll",
                    semantic_action: "scroll",
                    rung: Rung::Pixel,
                    batch,
                    point: Some(point),
                    success_message: format!("Scrolled {} at {}, {}", direction, x, y),
                    error_prefix: "Scroll failed",
                    detail: serde_json::json!({
                        "x": x,
                        "y": y,
                        "direction": direction,
                        "amount": amount,
                        "wheel_delta": delta,
                        "horizontal": horizontal,
                    }),
                })
            }
            "drag" => {
                let from_x = Self::coordinate_arg(args, "from_x")?;
                let from_y = Self::coordinate_arg(args, "from_y")?;
                let to_x = Self::coordinate_arg(args, "to_x")?;
                let to_y = Self::coordinate_arg(args, "to_y")?;
                let from = Point::new(from_x, from_y);
                let to = Point::new(to_x, to_y);
                let duration_ms = args.get("duration_ms").and_then(Value::as_u64);
                let steps = args
                    .get("steps")
                    .and_then(Value::as_u64)
                    .and_then(|value| u32::try_from(value).ok());
                let batch = InputBatch::new()
                    .drag_with_options(desktop, from, to, MouseButton::Left, duration_ms, steps)
                    .map_err(invalid_batch)?;
                Ok(NativeInputPlan {
                    action: "drag",
                    semantic_action: "drag",
                    rung: Rung::Pixel,
                    batch,
                    point: Some(from),
                    success_message: format!(
                        "Dragged from ({}, {}) to ({}, {})",
                        from_x, from_y, to_x, to_y
                    ),
                    error_prefix: "Drag failed",
                    detail: serde_json::json!({
                        "from": { "x": from_x, "y": from_y },
                        "to": { "x": to_x, "y": to_y },
                        "button": "left",
                    }),
                })
            }
            "type" => {
                let text = match args.get("text") {
                    None | Some(Value::Null) => "",
                    Some(value) => value
                        .as_str()
                        .ok_or_else(|| "argument 'text' must be a string".to_string())?,
                };
                let replace = args
                    .get("replace")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let interval_ms = args.get("interval_ms").and_then(Value::as_u64);
                // Native text is literal Unicode code units: SendKeys syntax
                // characters such as `+ ^ % ~ ( ) { }` are ordinary text here.
                let batch = InputBatch::new()
                    .text_with_options(text, replace, interval_ms)
                    .map_err(invalid_batch)?;
                Ok(NativeInputPlan {
                    action: "type",
                    semantic_action: "type",
                    rung: Rung::Keyboard,
                    batch,
                    point: None,
                    success_message: format!("Typed: {}", text),
                    error_prefix: "Type failed",
                    detail: serde_json::json!({
                        "characters": text.chars().count(),
                        "utf16_units": text.encode_utf16().count(),
                    }),
                })
            }
            "key" => {
                let keys: Vec<String> = match args.get("keys") {
                    None | Some(Value::Null) => Vec::new(),
                    Some(value) => value
                        .as_array()
                        .ok_or_else(|| "argument 'keys' must be an array of strings".to_string())?
                        .iter()
                        .map(|item| {
                            item.as_str().map(String::from).ok_or_else(|| {
                                "argument 'keys' must contain only strings".to_string()
                            })
                        })
                        .collect::<std::result::Result<Vec<_>, _>>()?,
                };
                if keys.is_empty() {
                    return Err("argument 'keys' must name at least one key".to_string());
                }
                let batch = if keys.len() == 1 {
                    InputBatch::new().key(&keys[0])
                } else {
                    InputBatch::new().hotkey(&keys.join("+"))
                }
                .map_err(invalid_batch)?;
                Ok(NativeInputPlan {
                    action: "key",
                    semantic_action: "key_press",
                    rung: Rung::Keyboard,
                    batch,
                    point: None,
                    success_message: format!("Pressed: {:?}", keys),
                    error_prefix: "Key press failed",
                    detail: serde_json::json!({ "keys": keys }),
                })
            }
            other => Err(format!("action '{other}' is not a native input action")),
        }
    }

    /// Map a native dispatch outcome onto the tool result shape, preserving
    /// the legacy success strings and carrying structured evidence.
    #[cfg(any(target_os = "windows", test))]
    fn native_input_tool_result(
        plan: &NativeInputPlan,
        mut result: ActionResult,
    ) -> ToolExecutionResult {
        let evidence = result.evidence.clone();
        if let Some(evidence) = evidence.clone() {
            result = result.with_evidence(evidence);
        }
        let mut data = serde_json::Map::new();
        data.insert("action".to_string(), serde_json::json!(plan.action));
        data.insert("semantic_action".to_string(), serde_json::json!(plan.semantic_action));
        data.insert("backend".to_string(), serde_json::json!("native"));
        data.insert("backend_path".to_string(), serde_json::json!("native"));
        data.insert("success".to_string(), serde_json::json!(result.success));
        data.insert("rung".to_string(), serde_json::json!(plan.rung.rung_name()));
        data.insert("request".to_string(), plan.detail.clone());
        if let Some(Value::Object(fields)) = result.data.take() {
            for (key, value) in fields {
                data.entry(key).or_insert(value);
            }
        }
        if let Some(evidence) = &evidence {
            data.insert(
                "evidence".to_string(),
                serde_json::to_value(evidence).unwrap_or(Value::Null),
            );
        }
        if result.success {
            ToolExecutionResult::success(plan.success_message.clone())
                .with_data(Value::Object(data))
        } else {
            let message = format!("{}: {}", plan.error_prefix, result.message);
            data.insert("error".to_string(), serde_json::json!(message));
            ToolExecutionResult::error(message).with_data(Value::Object(data))
        }
    }

    /// Refuse a native input action at preflight without dispatching anything.
    #[cfg(any(target_os = "windows", test))]
    fn native_preflight_refusal_result(
        plan: &NativeInputPlan,
        refusal: &PreflightRefusal,
    ) -> ToolExecutionResult {
        let evidence = ActionEvidence::new(plan.rung, ActionEffect::Refused)
            .with_delivery(DeliveryDisposition::NotDelivered)
            .with_recovery(refusal.recovery.clone())
            .with_preflight_refusal(refusal.clone());
        let result = ActionResult::error(format!(
            "refused: {}: {} — {}",
            refusal.code.as_str(),
            refusal.detail,
            refusal.recovery
        ))
        .with_data(serde_json::json!({
            "action": plan.semantic_action,
            "refusal": {
                "code": refusal.code.as_str(),
                "detail": refusal.detail,
                "recovery": refusal.recovery,
            },
        }))
        .with_evidence(evidence);
        Self::native_input_tool_result(plan, result)
    }

    /// Structured failure for arguments or a runtime that cannot produce a
    /// native batch at all. No fallback to PowerShell: rollback is the
    /// explicit `SYSCITY_WINDOWS_NATIVE_INPUT=0` switch only.
    #[cfg(target_os = "windows")]
    fn native_input_failure(
        action: &str,
        message: impl Into<String>,
        request: Option<Value>,
    ) -> ToolExecutionResult {
        let message = message.into();
        let mut data = serde_json::Map::new();
        data.insert("action".to_string(), serde_json::json!(action));
        data.insert("backend".to_string(), serde_json::json!("native"));
        data.insert("backend_path".to_string(), serde_json::json!("native"));
        data.insert("success".to_string(), serde_json::json!(false));
        data.insert("error".to_string(), serde_json::json!(message));
        if let Some(request) = request {
            data.insert("request".to_string(), request);
        }
        ToolExecutionResult::error(message).with_data(Value::Object(data))
    }

    /// Route the physical input actions through the native runtime.
    ///
    /// Returns `None` only for window-management actions or when the operator
    /// explicitly rolled back with `SYSCITY_WINDOWS_NATIVE_INPUT=0`; a runtime
    /// that cannot initialize fails closed with a structured error.
    #[cfg(target_os = "windows")]
    fn try_native_input(action: &str, args: &Value) -> Option<ToolExecutionResult> {
        if !matches!(action, "click" | "double_click" | "move" | "scroll" | "drag" | "type" | "key")
        {
            return None;
        }
        let switches = crate::platform_windows::env::WindowsNativeSwitches::from_env();
        if !switches.native_input {
            return None;
        }
        let runtime = match crate::platform_windows::runtime::shared_windows_runtime() {
            Ok(runtime) => runtime,
            Err(error) => {
                tracing::warn!(
                    "Native Windows input runtime unavailable ({error}); refusing instead of running legacy PowerShell"
                );
                return Some(Self::native_input_failure(
                    action,
                    format!(
                        "{}: native Windows input unavailable: {error}",
                        Self::native_error_prefix(action)
                    ),
                    None,
                ));
            }
        };
        let desktop = match runtime.current_desktop() {
            Ok(desktop) => desktop,
            Err(error) => {
                return Some(Self::native_input_failure(
                    action,
                    format!(
                        "{}: desktop geometry unavailable: {}",
                        Self::native_error_prefix(action),
                        error.detail()
                    ),
                    None,
                ));
            }
        };
        let plan = match Self::native_input_plan(action, args, &desktop) {
            Ok(plan) => plan,
            Err(error) => {
                return Some(Self::native_input_failure(
                    action,
                    format!("{}: {error}", Self::native_error_prefix(action)),
                    None,
                ));
            }
        };
        let point = plan.point.unwrap_or_else(|| Point::new(0, 0));
        let action = match plan.semantic_action {
            "click" => crate::DesktopAction::Click {
                target: crate::ClickTarget::Coordinate(point),
                button: crate::MouseButton::Left,
            },
            "double_click" => crate::DesktopAction::DoubleClick {
                target: crate::ClickTarget::Coordinate(point),
                button: crate::MouseButton::Left,
            },
            "pointer_move" => crate::DesktopAction::PointerMove { to: point },
            "scroll" => crate::DesktopAction::Scroll {
                target: crate::ClickTarget::Coordinate(point),
                direction: crate::ScrollDirection::Down,
                amount: 0,
            },
            "drag" => crate::DesktopAction::Drag {
                from: crate::ClickTarget::Coordinate(point),
                to: crate::ClickTarget::Coordinate(point),
                duration_ms: None,
                steps: None,
            },
            "type" => crate::DesktopAction::Type {
                text: String::new(),
                target: None,
                replace: false,
                interval_ms: None,
            },
            "key_press" => crate::DesktopAction::KeyPress { keys: Vec::new() },
            _ => crate::DesktopAction::ReadUiTree { app: None },
        };
        let request = crate::PreflightRequest::new(action, 0)
            .with_target(
                plan.point
                    .map(|point| crate::element_index::ActionTarget::point(point.x, point.y)),
            )
            .with_rung(plan.rung);
        if let crate::PreflightVerdict::Refused(refusal) = runtime.preflight(&request) {
            return Some(Self::native_preflight_refusal_result(&plan, &refusal));
        }
        match runtime.dispatch_input(plan.rung, plan.semantic_action, &plan.batch) {
            Ok(result) => Some(Self::native_input_tool_result(&plan, result)),
            Err(error) => Some(Self::native_input_failure(
                plan.action,
                format!("{}: {error}", plan.error_prefix),
                Some(plan.detail.clone()),
            )),
        }
    }

    /// Turn a legacy window-management tool call into a native command.
    ///
    /// Returns `None` for input actions (handled by `try_native_input`) and
    /// unknown actions (left to the legacy match, whose unknown-action error
    /// stays unchanged). `Err` is the exact tool error text for a missing or
    /// out-of-range argument.
    #[cfg(any(target_os = "windows", test))]
    fn plan_native_window_command(
        action: &str,
        args: &Value,
    ) -> Option<std::result::Result<NativeWindowCommand, String>> {
        let name = || args.get("name").and_then(Value::as_str).map(str::to_string);
        match action {
            "inspect" => Some(Ok(NativeWindowCommand::Inspect)),
            "list_windows" => Some(Ok(NativeWindowCommand::List)),
            "activate_window" => Some(match name() {
                Some(name) => Ok(NativeWindowCommand::Activate(name)),
                None => Err("Provide 'name' to activate a window".to_string()),
            }),
            "close_window" => Some(match name() {
                Some(name) => Ok(NativeWindowCommand::Close(name)),
                None => Err("Provide 'name' to close a window".to_string()),
            }),
            "get_window_geometry" => Some(match name() {
                Some(name) => Ok(NativeWindowCommand::Geometry(name)),
                None => Err("Provide 'name' for get_window_geometry".to_string()),
            }),
            "move_window" => {
                let x = args.get("x").and_then(Value::as_i64);
                let y = args.get("y").and_then(Value::as_i64);
                Some(match (name(), x, y) {
                    (Some(name), Some(x), Some(y)) => match (i32::try_from(x), i32::try_from(y)) {
                        (Ok(x), Ok(y)) => Ok(NativeWindowCommand::Move { name, x, y }),
                        _ => Err(format!(
                            "Move window failed: coordinates {x} and {y} are outside the \
                             32-bit signed range"
                        )),
                    },
                    _ => Err("Provide 'name', 'x', 'y' for move_window".to_string()),
                })
            }
            "resize_window" => {
                let width = args.get("width").and_then(Value::as_u64);
                let height = args.get("height").and_then(Value::as_u64);
                Some(match (name(), width, height) {
                    (Some(name), Some(width), Some(height)) => {
                        match (i32::try_from(width), i32::try_from(height)) {
                            (Ok(width), Ok(height)) => {
                                Ok(NativeWindowCommand::Resize { name, width, height })
                            }
                            _ => Err(format!(
                                "Resize window failed: dimensions {width}x{height} are outside \
                                 the 32-bit signed range"
                            )),
                        }
                    }
                    _ => Err("Provide 'name', 'width', 'height' for resize_window".to_string()),
                })
            }
            "minimize_window" => Some(match name() {
                Some(name) => Ok(NativeWindowCommand::Minimize(name)),
                None => Err("Provide 'name' for minimize_window".to_string()),
            }),
            "maximize_window" => Some(match name() {
                Some(name) => Ok(NativeWindowCommand::Maximize(name)),
                None => Err("Provide 'name' for maximize_window".to_string()),
            }),
            _ => None,
        }
    }

    /// Route window management through native Win32 unless the operator rolled
    /// back with `SYSCITY_WINDOWS_NATIVE_WINDOW_MGMT=0`.
    #[cfg(target_os = "windows")]
    async fn try_native_window_action(action: &str, args: &Value) -> Option<ToolExecutionResult> {
        let switches = crate::platform_windows::env::WindowsNativeSwitches::from_env();
        if !switches.native_window_management {
            return None;
        }
        let planned = Self::plan_native_window_command(action, args)?;
        match planned {
            Err(message) => Some(ToolExecutionResult::error(message)),
            Ok(command) => {
                let prefix = command.failure_prefix();
                match tokio::task::spawn_blocking(move || {
                    Self::execute_native_window_command(command)
                })
                .await
                {
                    Ok(result) => Some(result),
                    Err(error) => Some(ToolExecutionResult::error(format!(
                        "{prefix}: native window action task failed: {error}"
                    ))),
                }
            }
        }
    }

    /// Execute one validated native window command on a blocking thread.
    #[cfg(target_os = "windows")]
    fn execute_native_window_command(command: NativeWindowCommand) -> ToolExecutionResult {
        use crate::platform_windows::win32;
        match command {
            NativeWindowCommand::Inspect => {
                let raw = win32::inspect_foreground_window();
                ToolExecutionResult::success(raw.clone())
                    .with_data(serde_json::json!({ "raw": raw }))
            }
            NativeWindowCommand::List => match win32::list_native_windows() {
                Ok(lines) => {
                    let windows = parse_list_windows(&lines);
                    ToolExecutionResult::success(format!("Windows:\n{lines}"))
                        .with_data(serde_json::json!({ "windows": windows }))
                }
                Err(detail) => ToolExecutionResult::error(format!("List windows failed: {detail}")),
            },
            NativeWindowCommand::Activate(name) => match win32::activate_window(&name) {
                Ok(title) => ToolExecutionResult::success(format!("Activated: {title}")),
                Err(detail) => ToolExecutionResult::error(format!("Activate failed: {detail}")),
            },
            NativeWindowCommand::Close(name) => match win32::close_window(&name) {
                Ok(title) => ToolExecutionResult::success(format!("Closed: {title}")),
                Err(detail) => ToolExecutionResult::error(format!("Close failed: {detail}")),
            },
            NativeWindowCommand::Geometry(name) => match win32::get_window_geometry(&name) {
                Ok(rect) => ToolExecutionResult::success(format!(
                    "{},{},{},{}",
                    rect.x, rect.y, rect.width, rect.height
                )),
                Err(detail) => ToolExecutionResult::error(format!("Get geometry failed: {detail}")),
            },
            NativeWindowCommand::Move { name, x, y } => match win32::move_window(&name, x, y) {
                Ok(title) => ToolExecutionResult::success(format!("Moved: {title}")),
                Err(detail) => ToolExecutionResult::error(format!("Move window failed: {detail}")),
            },
            NativeWindowCommand::Resize { name, width, height } => {
                match win32::resize_window(&name, width, height) {
                    Ok(title) => ToolExecutionResult::success(format!("Resized: {title}")),
                    Err(detail) => {
                        ToolExecutionResult::error(format!("Resize window failed: {detail}"))
                    }
                }
            }
            NativeWindowCommand::Minimize(name) => match win32::minimize_window(&name) {
                Ok(title) => ToolExecutionResult::success(format!("Minimized: {title}")),
                Err(detail) => ToolExecutionResult::error(format!("Minimize failed: {detail}")),
            },
            NativeWindowCommand::Maximize(name) => match win32::maximize_window(&name) {
                Ok(title) => ToolExecutionResult::success(format!("Maximized: {title}")),
                Err(detail) => ToolExecutionResult::error(format!("Maximize failed: {detail}")),
            },
        }
    }

    async fn run_ps(script: &str) -> crate::Result<(bool, String, String)> {
        let output = timeout(
            Duration::from_secs(15),
            Command::new("powershell")
                .args([
                    "-NoProfile",
                    "-ExecutionPolicy",
                    "Bypass",
                    "-Command",
                    script,
                ])
                .output(),
        )
        .await;
        match output {
            Ok(Ok(out)) => {
                let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
                let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
                Ok((out.status.success(), stdout, stderr))
            }
            Ok(Err(e)) => Ok((false, String::new(), format!("PowerShell spawn error: {}", e))),
            Err(_) => Ok((false, String::new(), "PowerShell timed out".to_string())),
        }
    }
}

#[async_trait]
impl Tool for DesktopControlTool {
    fn name(&self) -> &str {
        "windows_desktop_control"
    }

    fn description(&self) -> &str {
        "Control the Windows desktop. Pointer and keyboard actions use native SendInput with \
         preflight and held-input cleanup, and window inspection/management actions use native \
         Win32 by default; `SYSCITY_WINDOWS_NATIVE_INPUT=0` or \
         `SYSCITY_WINDOWS_NATIVE_WINDOW_MGMT=0` selects the legacy PowerShell paths. Input \
         goes to the live session: it moves the real pointer and types into whatever holds \
         focus, so on a desktop someone is using, say what you intend and ask before acting."
    }

    fn capabilities(&self) -> crate::platform_tools::ToolCapabilities {
        crate::platform_tools::capabilities::desktop_input(&["computer", "desktop", "windows"])
    }

    fn parameters_schema(&self) -> Value {
        create_schema(
            "Perform a desktop control action",
            serde_json::json!({
                "action": {
                    "type": "string",
                    "description": "Action: inspect, click, type, key, list_windows, activate_window",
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
                "text": {
                    "type": "string",
                    "description": "Text to type"
                },
                "replace": {
                    "type": "boolean",
                    "description": "Select existing text before typing (replace, not append)",
                    "default": false
                },
                "interval_ms": {
                    "type": "integer",
                    "description": "Delay between typed characters in milliseconds"
                },
                "keys": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Keys to press (e.g. ['ctrl', 'c'] sends ^c)"
                },
                "direction": {
                    "type": "string",
                    "description": "Scroll direction",
                    "enum": ["up", "down", "left", "right"]
                },
                "amount": {
                    "type": "integer",
                    "description": "Scroll amount (wheel clicks)",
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
                    "description": "Optional total drag duration in milliseconds"
                },
                "steps": {
                    "type": "integer",
                    "description": "Optional number of intermediate drag motion steps"
                },
                "name": {
                    "type": "string",
                    "description": "Window name for activate / close"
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
        let _target = crate::platform_tools::target_lock::TargetLocks::global()
            .lock_across_processes(crate::platform_tools::target_lock::DESKTOP)
            .await;
        let action = args
            .get("action")
            .and_then(|v| v.as_str())
            .unwrap_or("inspect");
        info!("Windows desktop control action: {}", action);

        #[cfg(target_os = "windows")]
        if let Some(result) = Self::try_native_input(action, &args) {
            return Ok(result);
        }

        #[cfg(target_os = "windows")]
        if let Some(result) = Self::try_native_window_action(action, &args).await {
            return Ok(result);
        }

        match action {
            "inspect" => {
                let script = r#"
Add-Type @"
using System;
using System.Runtime.InteropServices;
public class WinAPI {
    [DllImport("user32.dll")]
    public static extern IntPtr GetForegroundWindow();
    [DllImport("user32.dll", CharSet=CharSet.Auto)]
    public static extern int GetWindowText(IntPtr hWnd, System.Text.StringBuilder text, int count);
    [DllImport("user32.dll")]
    public static extern uint GetWindowThreadProcessId(IntPtr hWnd, out uint lpdwProcessId);
}
"@
$hwnd = [WinAPI]::GetForegroundWindow()
$title = New-Object System.Text.StringBuilder 256
[WinAPI]::GetWindowText($hwnd, $title, 256) | Out-Null
$pid = 0
[WinAPI]::GetWindowThreadProcessId($hwnd, [ref]$pid) | Out-Null
$proc = Get-Process -Id $pid -ErrorAction SilentlyContinue
"Window: $($title.ToString())`nPID: $pid`nProcess: $($proc.ProcessName)"
"#;
                let (ok, stdout, err) = Self::run_ps(script).await?;
                if ok {
                    let raw = stdout.clone();
                    Ok(ToolExecutionResult::success(stdout).with_data(serde_json::json!({
                        "raw": raw
                    })))
                } else {
                    Ok(ToolExecutionResult::error(format!("Inspect failed: {}", err)))
                }
            }
            "click" => {
                let x = args.get("x").and_then(|v| v.as_i64()).unwrap_or(0);
                let y = args.get("y").and_then(|v| v.as_i64()).unwrap_or(0);
                let button = args.get("button").and_then(|v| v.as_u64()).unwrap_or(1);
                // MOUSEEVENTF: left down/up 0x02/0x04, right 0x08/0x10,
                // middle 0x20/0x40. The previous script always sent left.
                let (down, up) = match button {
                    3 => ("0x08", "0x10"),
                    2 => ("0x20", "0x40"),
                    _ => ("0x02", "0x04"),
                };
                let script = format!(
                    r#"
Add-Type -AssemblyName System.Windows.Forms
[System.Windows.Forms.Cursor]::Position = New-Object System.Drawing.Point({}, {})
Add-Type @"
using System; using System.Runtime.InteropServices;
public class Click {{ [DllImport("user32.dll")] public static extern void mouse_event(uint dwFlags, uint dx, uint dy, uint dwData, int dwExtraInfo); }}
"@
[Click]::mouse_event({down}, 0, 0, 0, 0)
[Click]::mouse_event({up}, 0, 0, 0, 0)
"#,
                    x, y
                );
                let (ok, _, err) = Self::run_ps(&script).await?;
                if ok {
                    Ok(ToolExecutionResult::success(format!("Clicked at {}, {}", x, y)))
                } else {
                    Ok(ToolExecutionResult::error(format!("Click failed: {}", err)))
                }
            }
            // A bare pointer move: no button is pressed, so this is a hover
            // and not half a click. `Cursor::Position` is the whole gesture.
            "move" => {
                let x = args.get("x").and_then(|v| v.as_i64()).unwrap_or(0);
                let y = args.get("y").and_then(|v| v.as_i64()).unwrap_or(0);
                let script = format!(
                    r#"
Add-Type -AssemblyName System.Windows.Forms
[System.Windows.Forms.Cursor]::Position = New-Object System.Drawing.Point({}, {})
"#,
                    x, y
                );
                let (ok, _, err) = Self::run_ps(&script).await?;
                if ok {
                    Ok(ToolExecutionResult::success(format!("Moved the pointer to {}, {}", x, y)))
                } else {
                    Ok(ToolExecutionResult::error(format!("Move failed: {}", err)))
                }
            }
            "double_click" => {
                let x = args.get("x").and_then(|v| v.as_i64()).unwrap_or(0);
                let y = args.get("y").and_then(|v| v.as_i64()).unwrap_or(0);
                let button = args.get("button").and_then(|v| v.as_u64()).unwrap_or(1);
                let (down, up) = match button {
                    3 => ("0x08", "0x10"),
                    2 => ("0x20", "0x40"),
                    _ => ("0x02", "0x04"),
                };
                let script = format!(
                    r#"
Add-Type -AssemblyName System.Windows.Forms
[System.Windows.Forms.Cursor]::Position = New-Object System.Drawing.Point({}, {})
Add-Type @"
using System; using System.Runtime.InteropServices;
public class Click {{ [DllImport("user32.dll")] public static extern void mouse_event(uint dwFlags, uint dx, uint dy, uint dwData, int dwExtraInfo); }}
"@
[Click]::mouse_event({down}, 0, 0, 0, 0)
[Click]::mouse_event({up}, 0, 0, 0, 0)
Start-Sleep -Milliseconds 50
[Click]::mouse_event({down}, 0, 0, 0, 0)
[Click]::mouse_event({up}, 0, 0, 0, 0)
"#,
                    x, y
                );
                let (ok, _, err) = Self::run_ps(&script).await?;
                if ok {
                    Ok(ToolExecutionResult::success(format!("Double-clicked at {}, {}", x, y)))
                } else {
                    Ok(ToolExecutionResult::error(format!("Double-click failed: {}", err)))
                }
            }
            "scroll" => {
                let x = args.get("x").and_then(|v| v.as_i64()).unwrap_or(0);
                let y = args.get("y").and_then(|v| v.as_i64()).unwrap_or(0);
                let direction = args
                    .get("direction")
                    .and_then(|v| v.as_str())
                    .unwrap_or("down");
                let amount = args.get("amount").and_then(|v| v.as_u64()).unwrap_or(3);
                let wheel_flag = match direction {
                    "up" => 0x0800u32,
                    "down" => 0x0800u32,
                    "left" => 0x1000u32,
                    "right" => 0x1000u32,
                    other => {
                        return Ok(ToolExecutionResult::error(format!(
                            "Unknown scroll direction '{other}'; expected up/down/left/right"
                        )));
                    }
                };
                let delta: i64 = match direction {
                    "up" | "right" => 120i64 * amount as i64,
                    "down" | "left" => -120i64 * amount as i64,
                    _ => 0,
                };
                let script = format!(
                    r#"
Add-Type -AssemblyName System.Windows.Forms
[System.Windows.Forms.Cursor]::Position = New-Object System.Drawing.Point({}, {})
Add-Type @"
using System; using System.Runtime.InteropServices;
public class Click {{ [DllImport("user32.dll")] public static extern void mouse_event(uint dwFlags, uint dx, uint dy, uint dwData, int dwExtraInfo); }}
"@
[Click]::mouse_event({wheel_flag}, 0, 0, {}, 0)
"#,
                    x, y, delta
                );
                let (ok, _, err) = Self::run_ps(&script).await?;
                if ok {
                    Ok(ToolExecutionResult::success(format!(
                        "Scrolled {} at {}, {}",
                        direction, x, y
                    )))
                } else {
                    Ok(ToolExecutionResult::error(format!("Scroll failed: {}", err)))
                }
            }
            "drag" => {
                let from_x = args.get("from_x").and_then(|v| v.as_i64()).unwrap_or(0);
                let from_y = args.get("from_y").and_then(|v| v.as_i64()).unwrap_or(0);
                let to_x = args.get("to_x").and_then(|v| v.as_i64()).unwrap_or(0);
                let to_y = args.get("to_y").and_then(|v| v.as_i64()).unwrap_or(0);
                let script = Self::build_drag_script(from_x, from_y, to_x, to_y);
                let (ok, stdout, err) = Self::run_ps(&script).await?;
                let output = stdout.trim().to_string();
                if output.starts_with("release-failed:") {
                    // The button may still be held: a failure the caller
                    // must see, not a drag that "mostly worked".
                    return Ok(ToolExecutionResult::error(output));
                }
                if output.starts_with("emergency-release:") {
                    let mut result = ToolExecutionResult::error(format!("Drag failed: {}", output));
                    result.data = Some(serde_json::json!({
                        "emergency_release_posted": true,
                    }));
                    return Ok(result);
                }
                if ok {
                    Ok(ToolExecutionResult::success(format!(
                        "Dragged from ({}, {}) to ({}, {})",
                        from_x, from_y, to_x, to_y
                    )))
                } else {
                    Ok(ToolExecutionResult::error(format!("Drag failed: {}", err)))
                }
            }
            "type" => {
                let text = args.get("text").and_then(|v| v.as_str()).unwrap_or("");
                let script = format!(
                    r#"
Add-Type -AssemblyName System.Windows.Forms
[System.Windows.Forms.SendKeys]::SendWait('{}')
"#,
                    text.replace("'", "''")
                );
                let (ok, _, err) = Self::run_ps(&script).await?;
                if ok {
                    Ok(ToolExecutionResult::success(format!("Typed: {}", text)))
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

                // Convert to SendKeys format
                let sendkeys = keys
                    .iter()
                    .map(|k| match crate::canonical_key(k) {
                        "ctrl" | "control" => "^".to_string(),
                        "alt" => "%".to_string(),
                        "shift" => "+".to_string(),
                        "enter" => "~".to_string(),
                        "space" => " ".to_string(),
                        "backspace" => "{BS}".to_string(),
                        "tab" => "{TAB}".to_string(),
                        "escape" => "{ESC}".to_string(),
                        "up" => "{UP}".to_string(),
                        "down" => "{DOWN}".to_string(),
                        "left" => "{LEFT}".to_string(),
                        "right" => "{RIGHT}".to_string(),
                        "home" => "{HOME}".to_string(),
                        "end" => "{END}".to_string(),
                        "pageup" => "{PGUP}".to_string(),
                        "pagedown" => "{PGDN}".to_string(),
                        k => k.to_string(),
                    })
                    .collect::<String>();

                let script = format!(
                    r#"
Add-Type -AssemblyName System.Windows.Forms
[System.Windows.Forms.SendKeys]::SendWait('{}')
"#,
                    sendkeys.replace("'", "''")
                );
                let (ok, _, err) = Self::run_ps(&script).await?;
                if ok {
                    Ok(ToolExecutionResult::success(format!("Pressed: {:?}", keys)))
                } else {
                    Ok(ToolExecutionResult::error(format!("Key press failed: {}", err)))
                }
            }
            "activate_window" => {
                let name = args.get("name").and_then(|v| v.as_str());
                if let Some(n) = name {
                    let script = format!(
                        r#"
$proc = Get-Process | Where-Object {{ $_.MainWindowTitle -like '*{name}*' }} | Select-Object -First 1
if ($proc -ne $null) {{
    Add-Type @"
using System; using System.Runtime.InteropServices;
public class WinAPI {{
    [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr hWnd);
    [DllImport("user32.dll")] public static extern bool ShowWindowAsync(IntPtr hWnd, int nCmdShow);
}}
"@
    [WinAPI]::ShowWindowAsync($proc.MainWindowHandle, 1) | Out-Null
    [WinAPI]::SetForegroundWindow($proc.MainWindowHandle) | Out-Null
    "Activated: $($proc.MainWindowTitle)"
}} else {{
    Write-Error "Window not found"
}}
"#,
                        name = n.replace("'", "''")
                    );
                    let (ok, stdout, err) = Self::run_ps(&script).await?;
                    if ok {
                        Ok(ToolExecutionResult::success(stdout))
                    } else {
                        Ok(ToolExecutionResult::error(format!("Activate failed: {}", err)))
                    }
                } else {
                    Ok(ToolExecutionResult::error(
                        "Provide 'name' to activate a window".to_string(),
                    ))
                }
            }
            "close_window" => {
                let name = args.get("name").and_then(|v| v.as_str());
                if let Some(n) = name {
                    let script = format!(
                        r#"
$proc = Get-Process | Where-Object {{ $_.MainWindowTitle -like '*{name}*' }} | Select-Object -First 1
if ($proc -ne $null) {{
    $proc.CloseMainWindow() | Out-Null
    Start-Sleep -Milliseconds 500
    if (!$proc.HasExited) {{ Stop-Process -Id $proc.Id -Force }}
    "Closed: $($proc.MainWindowTitle)"
}} else {{
    Write-Error "Window not found"
}}
"#,
                        name = n.replace("'", "''")
                    );
                    let (ok, stdout, err) = Self::run_ps(&script).await?;
                    if ok {
                        Ok(ToolExecutionResult::success(stdout))
                    } else {
                        Ok(ToolExecutionResult::error(format!("Close failed: {}", err)))
                    }
                } else {
                    Ok(ToolExecutionResult::error("Provide 'name' to close a window".to_string()))
                }
            }
            // ── Window management ──────────────────────────────────────────
            "list_windows" => {
                let (ok, stdout, err) = Self::run_ps(Self::build_list_windows_script()).await?;
                if ok {
                    // Keep the text (the prompt's text shape still reads it) but
                    // attach typed records so the `[minimised]` marker reaches
                    // the model — the raw list cannot say which window is in the
                    // taskbar.
                    let windows = parse_list_windows(&stdout);
                    Ok(ToolExecutionResult::success(format!("Windows:\n{}", stdout))
                        .with_data(serde_json::json!({ "windows": windows })))
                } else {
                    Ok(ToolExecutionResult::error(format!("List windows failed: {}", err)))
                }
            }
            "get_window_geometry" => {
                let name = args.get("name").and_then(|v| v.as_str());
                if let Some(n) = name {
                    let script = format!(
                        r#"
$proc = Get-Process | Where-Object {{ $_.MainWindowTitle -like '*{name}*' }} | Select-Object -First 1
if ($proc -ne $null) {{
    Add-Type @"
using System; using System.Runtime.InteropServices;
public class WinAPI {{
    [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr hWnd, out RECT lpRect);
    public struct RECT {{ public int Left; public int Top; public int Right; public int Bottom; }}
}}
"@
    $r = New-Object WinAPI+RECT
    [WinAPI]::GetWindowRect($proc.MainWindowHandle, [ref]$r) | Out-Null
    "$($r.Left),$($r.Top),$($r.Right - $r.Left),$($r.Bottom - $r.Top)"
}} else {{
    Write-Error "Window not found"
}}
"#,
                        name = n.replace("'", "''")
                    );
                    let (ok, stdout, err) = Self::run_ps(&script).await?;
                    if ok {
                        Ok(ToolExecutionResult::success(stdout))
                    } else {
                        Ok(ToolExecutionResult::error(format!("Get geometry failed: {}", err)))
                    }
                } else {
                    Ok(ToolExecutionResult::error(
                        "Provide 'name' for get_window_geometry".to_string(),
                    ))
                }
            }
            "move_window" => {
                let name = args.get("name").and_then(|v| v.as_str());
                let x = args.get("x").and_then(|v| v.as_i64());
                let y = args.get("y").and_then(|v| v.as_i64());
                if let (Some(n), Some(xv), Some(yv)) = (name, x, y) {
                    let script = format!(
                        r#"
Add-Type @"
using System; using System.Runtime.InteropServices;
public class WinAPI {{
    [DllImport("user32.dll")] public static extern bool SetWindowPos(IntPtr hWnd, IntPtr hWndInsertAfter, int X, int Y, int cx, int cy, uint uFlags);
}}
"@
$proc = Get-Process | Where-Object {{ $_.MainWindowTitle -like '*{name}*' }} | Select-Object -First 1
if ($proc -ne $null) {{
    [WinAPI]::SetWindowPos($proc.MainWindowHandle, [IntPtr]::Zero, {x}, {y}, 0, 0, 0x0001) | Out-Null
    "Moved: $($proc.MainWindowTitle)"
}} else {{ Write-Error "Window not found" }}
"#,
                        name = n.replace("'", "''"),
                        x = xv,
                        y = yv
                    );
                    let (ok, stdout, err) = Self::run_ps(&script).await?;
                    if ok {
                        Ok(ToolExecutionResult::success(stdout))
                    } else {
                        Ok(ToolExecutionResult::error(format!("Move window failed: {}", err)))
                    }
                } else {
                    Ok(ToolExecutionResult::error(
                        "Provide 'name', 'x', 'y' for move_window".to_string(),
                    ))
                }
            }
            "resize_window" => {
                let name = args.get("name").and_then(|v| v.as_str());
                let width = args.get("width").and_then(|v| v.as_u64());
                let height = args.get("height").and_then(|v| v.as_u64());
                if let (Some(n), Some(w), Some(h)) = (name, width, height) {
                    let script = format!(
                        r#"
Add-Type @"
using System; using System.Runtime.InteropServices;
public class WinAPI {{
    [DllImport("user32.dll")] public static extern bool SetWindowPos(IntPtr hWnd, IntPtr hWndInsertAfter, int X, int Y, int cx, int cy, uint uFlags);
}}
"@
$proc = Get-Process | Where-Object {{ $_.MainWindowTitle -like '*{name}*' }} | Select-Object -First 1
if ($proc -ne $null) {{
    [WinAPI]::SetWindowPos($proc.MainWindowHandle, [IntPtr]::Zero, 0, 0, {w}, {h}, 0x0002) | Out-Null
    "Resized: $($proc.MainWindowTitle)"
}} else {{ Write-Error "Window not found" }}
"#,
                        name = n.replace("'", "''"),
                        w = w,
                        h = h
                    );
                    let (ok, stdout, err) = Self::run_ps(&script).await?;
                    if ok {
                        Ok(ToolExecutionResult::success(stdout))
                    } else {
                        Ok(ToolExecutionResult::error(format!("Resize window failed: {}", err)))
                    }
                } else {
                    Ok(ToolExecutionResult::error(
                        "Provide 'name', 'width', 'height' for resize_window".to_string(),
                    ))
                }
            }
            "minimize_window" => {
                let name = args.get("name").and_then(|v| v.as_str());
                if let Some(n) = name {
                    let script = format!(
                        r#"
Add-Type @"
using System; using System.Runtime.InteropServices;
public class WinAPI {{
    [DllImport("user32.dll")] public static extern bool ShowWindowAsync(IntPtr hWnd, int nCmdShow);
}}
"@
$proc = Get-Process | Where-Object {{ $_.MainWindowTitle -like '*{name}*' }} | Select-Object -First 1
if ($proc -ne $null) {{
    [WinAPI]::ShowWindowAsync($proc.MainWindowHandle, 6) | Out-Null
    "Minimized: $($proc.MainWindowTitle)"
}} else {{ Write-Error "Window not found" }}
"#,
                        name = n.replace("'", "''")
                    );
                    let (ok, stdout, err) = Self::run_ps(&script).await?;
                    if ok {
                        Ok(ToolExecutionResult::success(stdout))
                    } else {
                        Ok(ToolExecutionResult::error(format!("Minimize failed: {}", err)))
                    }
                } else {
                    Ok(ToolExecutionResult::error("Provide 'name' for minimize_window".to_string()))
                }
            }
            "maximize_window" => {
                let name = args.get("name").and_then(|v| v.as_str());
                if let Some(n) = name {
                    let script = format!(
                        r#"
Add-Type @"
using System; using System.Runtime.InteropServices;
public class WinAPI {{
    [DllImport("user32.dll")] public static extern bool ShowWindowAsync(IntPtr hWnd, int nCmdShow);
}}
"@
$proc = Get-Process | Where-Object {{ $_.MainWindowTitle -like '*{name}*' }} | Select-Object -First 1
if ($proc -ne $null) {{
    [WinAPI]::ShowWindowAsync($proc.MainWindowHandle, 3) | Out-Null
    "Maximized: $($proc.MainWindowTitle)"
}} else {{ Write-Error "Window not found" }}
"#,
                        name = n.replace("'", "''")
                    );
                    let (ok, stdout, err) = Self::run_ps(&script).await?;
                    if ok {
                        Ok(ToolExecutionResult::success(stdout))
                    } else {
                        Ok(ToolExecutionResult::error(format!("Maximize failed: {}", err)))
                    }
                } else {
                    Ok(ToolExecutionResult::error("Provide 'name' for maximize_window".to_string()))
                }
            }
            _ => Ok(ToolExecutionResult::error(format!("Unknown action: {}", action))),
        }
    }

    fn is_available(&self, _context: &ToolContext) -> bool {
        cfg!(target_os = "windows")
    }
}

/// Parse the `EnumAll()` output into typed window records.
///
/// The line format is seven `|||`-separated fields:
/// `hwnd|||title|||pid|||left,top,width,height|||focused|||iconic|||zoomed`.
/// The script strips `|` from titles, so a title can never introduce a
/// separator, and `splitn(7)` keeps a title that slipped a `|` through from
/// shifting the fields after it into another window's state.
///
/// Emitting typed records is what makes `[minimised]` reachable on Windows.
/// The tool used to return its raw text, and the prompt's window renderer only
/// knows the text shape when it carries a `Windows:` prefix — so a window hidden
/// in the taskbar read the same as one behind the front window, which is exactly
/// the distinction `activate_window` exists to resolve. macOS has produced typed
/// records for the same reason; this closes the gap for Windows.
///
/// A line with the wrong field count is skipped rather than shifted: the fields
/// before the title are machine-written, so a short line means the script
/// produced something this parser does not understand, and guessing would put a
/// process id where a title belongs.
fn parse_list_windows(output: &str) -> Vec<crate::WindowInfo> {
    output
        .lines()
        .filter_map(|line| {
            let line = line.trim();
            if line.is_empty() {
                return None;
            }
            let parts: Vec<&str> = line.splitn(7, "|||").collect();
            if parts.len() != 7 {
                tracing::debug!("skipping an unparseable window line: {line:?}");
                return None;
            }
            let title = parts[1].to_string();
            if title.trim().is_empty() {
                // The script already drops empty titles; a blank or
                // whitespace-only one here means the line is not a window
                // record worth naming — and every window action names a window
                // by a title substring, so one that is only spaces can never be
                // addressed.
                return None;
            }
            let pid = parts[2].parse().ok();
            let bounds = parse_bounds(parts[3]);
            Some(crate::WindowInfo {
                id: parts[0].to_string(),
                title,
                app_name: None,
                pid,
                bounds,
                minimized: parts[5] == "1",
                maximized: parts[6] == "1",
                focused: parts[4] == "1",
            })
        })
        .collect()
}

/// Parse the `left,top,width,height` bounds field.
///
/// All four have to be present and in range: a partially-read rectangle is not
/// a smaller rectangle, it is an unknown position, and reporting half of one
/// would put a window somewhere it is not.
fn parse_bounds(bounds: &str) -> Option<crate::Rect> {
    let mut nums = bounds.split(',');
    let x: i32 = nums.next()?.trim().parse().ok()?;
    let y: i32 = nums.next()?.trim().parse().ok()?;
    let width: i32 = nums.next()?.trim().parse().ok()?;
    let height: i32 = nums.next()?.trim().parse().ok()?;
    if nums.next().is_some() {
        return None;
    }
    let width = u32::try_from(width).ok()?;
    let height = u32::try_from(height).ok()?;
    Some(crate::Rect::new(x, y, width, height))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_desktop_control_tool_creation() {
        let tool = DesktopControlTool::new();
        assert_eq!(tool.name(), "windows_desktop_control");
    }

    #[test]
    fn native_window_plan_preserves_missing_argument_messages() {
        for (action, args, expected) in [
            ("activate_window", serde_json::json!({}), "Provide 'name' to activate a window"),
            ("close_window", serde_json::json!({}), "Provide 'name' to close a window"),
            (
                "get_window_geometry",
                serde_json::json!({}),
                "Provide 'name' for get_window_geometry",
            ),
            (
                "move_window",
                serde_json::json!({ "name": "Notes", "x": 1 }),
                "Provide 'name', 'x', 'y' for move_window",
            ),
            (
                "resize_window",
                serde_json::json!({ "name": "Notes", "width": 10 }),
                "Provide 'name', 'width', 'height' for resize_window",
            ),
            (
                "resize_window",
                serde_json::json!({ "name": "Notes", "width": -1, "height": 10 }),
                "Provide 'name', 'width', 'height' for resize_window",
            ),
            ("minimize_window", serde_json::json!({}), "Provide 'name' for minimize_window"),
            ("maximize_window", serde_json::json!({}), "Provide 'name' for maximize_window"),
        ] {
            match DesktopControlTool::plan_native_window_command(action, &args) {
                Some(Err(message)) => assert_eq!(message, expected, "{action}"),
                other => panic!("{action} produced {other:?}"),
            }
        }
    }

    #[test]
    fn native_window_plan_builds_commands_and_validates_ranges() {
        use NativeWindowCommand as Cmd;
        let plan = |action: &str, args: Value| {
            DesktopControlTool::plan_native_window_command(action, &args)
        };

        assert_eq!(plan("inspect", serde_json::json!({})), Some(Ok(Cmd::Inspect)));
        assert_eq!(plan("list_windows", serde_json::json!({})), Some(Ok(Cmd::List)));
        assert_eq!(
            plan("activate_window", serde_json::json!({ "name": "Notes" })),
            Some(Ok(Cmd::Activate("Notes".to_string())))
        );
        assert_eq!(
            plan("close_window", serde_json::json!({ "name": "Notes" })),
            Some(Ok(Cmd::Close("Notes".to_string())))
        );
        assert_eq!(
            plan("get_window_geometry", serde_json::json!({ "name": "Notes" })),
            Some(Ok(Cmd::Geometry("Notes".to_string())))
        );
        assert_eq!(
            plan("move_window", serde_json::json!({ "name": "Notes", "x": -100, "y": 40 })),
            Some(Ok(Cmd::Move {
                name: "Notes".to_string(),
                x: -100,
                y: 40
            }))
        );
        assert_eq!(
            plan(
                "resize_window",
                serde_json::json!({ "name": "Notes", "width": 800, "height": 600 })
            ),
            Some(Ok(Cmd::Resize {
                name: "Notes".to_string(),
                width: 800,
                height: 600
            }))
        );
        assert_eq!(
            plan("minimize_window", serde_json::json!({ "name": "Notes" })),
            Some(Ok(Cmd::Minimize("Notes".to_string())))
        );
        assert_eq!(
            plan("maximize_window", serde_json::json!({ "name": "Notes" })),
            Some(Ok(Cmd::Maximize("Notes".to_string())))
        );

        assert_eq!(
            plan(
                "move_window",
                serde_json::json!({ "name": "Notes", "x": 2_147_483_648i64, "y": 0 })
            ),
            Some(Err("Move window failed: coordinates 2147483648 and 0 are outside the 32-bit \
                 signed range"
                .to_string()))
        );
        assert_eq!(
            plan(
                "resize_window",
                serde_json::json!({ "name": "Notes", "width": 2_147_483_648u64, "height": 5 })
            ),
            Some(Err(
                "Resize window failed: dimensions 2147483648x5 are outside the 32-bit signed \
                 range"
                    .to_string()
            ))
        );

        // Input and unknown actions stay on their existing paths.
        assert_eq!(plan("click", serde_json::json!({})), None);
        assert_eq!(plan("not_an_action", serde_json::json!({})), None);
    }

    #[test]
    fn native_window_failure_prefixes_match_legacy_messages() {
        for (command, prefix) in [
            (NativeWindowCommand::Inspect, "Inspect failed"),
            (NativeWindowCommand::List, "List windows failed"),
            (NativeWindowCommand::Activate("x".to_string()), "Activate failed"),
            (NativeWindowCommand::Close("x".to_string()), "Close failed"),
            (NativeWindowCommand::Geometry("x".to_string()), "Get geometry failed"),
            (
                NativeWindowCommand::Move {
                    name: "x".to_string(),
                    x: 0,
                    y: 0,
                },
                "Move window failed",
            ),
            (
                NativeWindowCommand::Resize {
                    name: "x".to_string(),
                    width: 1,
                    height: 1,
                },
                "Resize window failed",
            ),
            (NativeWindowCommand::Minimize("x".to_string()), "Minimize failed"),
            (NativeWindowCommand::Maximize("x".to_string()), "Maximize failed"),
        ] {
            assert_eq!(command.failure_prefix(), prefix);
        }
    }

    #[test]
    fn native_window_list_lines_parse_into_typed_records() {
        use crate::platform_windows::win32_text::{format_window_list, WindowListRecord};
        let lines = format_window_list(&[
            WindowListRecord {
                hwnd: 12345,
                title: "Notes | Shopping".to_string(),
                pid: 4242,
                bounds: crate::Rect::new(10, 20, 800, 600),
                focused: false,
                minimized: true,
                maximized: false,
            },
            WindowListRecord {
                hwnd: 67890,
                title: "Calculator".to_string(),
                pid: 7,
                bounds: crate::Rect::new(0, 0, 400, 300),
                focused: true,
                minimized: false,
                maximized: true,
            },
        ]);
        let parsed = parse_list_windows(&lines);
        assert_eq!(parsed.len(), 2, "{parsed:?}");
        assert_eq!(parsed[0].id, "12345");
        assert_eq!(parsed[0].title, "Notes  Shopping");
        assert_eq!(parsed[0].pid, Some(4242));
        assert_eq!(parsed[0].bounds, Some(crate::Rect::new(10, 20, 800, 600)));
        assert!(parsed[0].minimized);
        assert!(!parsed[0].focused);
        assert_eq!(parsed[1].title, "Calculator");
        assert!(parsed[1].focused);
        assert!(parsed[1].maximized);
        assert!(!parsed[1].minimized);
    }

    /// The drag holds the left button across a move; if anything raises in
    /// between, the catch branch must post the release and say so.
    #[test]
    fn a_drag_script_releases_the_button_on_error() {
        let script = DesktopControlTool::build_drag_script(10, 20, 100, 120);
        assert!(script.contains("mouse_event(0x02"), "{script}");
        let error_branch = &script[script.find("catch {").expect("catch branch")..];
        assert!(
            error_branch.contains("mouse_event(0x04"),
            "the catch branch must release the button: {script}"
        );
        assert!(script.contains("emergency-release"), "{script}");
        assert!(script.contains("release-failed"), "{script}");
    }

    /// The iconic/zoomed state must be parenthesised before the separator is
    /// appended.
    ///
    /// This is a C# precedence fact, not a style preference: `?:` binds looser
    /// than `+`, so an unparenthesised `IsIconic(hWnd) ? "1" : "0" + "|||"`
    /// emits a bare `1` for a minimised window and glues the zoomed field onto
    /// it. The minimised line is the one the whole list exists for, so the bug
    /// would corrupt exactly the case it was meant to serve. The assertion is on
    /// the parenthesised form, so it fails if the parentheses are ever "tidied
    /// away".
    #[test]
    fn the_window_state_fields_keep_their_separator() {
        let script = DesktopControlTool::build_list_windows_script();
        assert!(
            script.contains(r#"(IsIconic(hWnd) ? "1" : "0") + "|||""#),
            "the iconic field must be parenthesised before its separator: {script}"
        );
        assert!(
            !script.contains(r#"IsIconic(hWnd) ? "1" : "0" + "|||""#),
            "an unparenthesised conditional appends the separator only in the else branch: {script}"
        );
    }

    /// A full line parses into a typed record, state included.
    ///
    /// Two windows, one minimised and one not, so a hardcoded `minimized: true`
    /// (or a reversed flag) cannot pass: the non-minimised line pins the false
    /// side, the minimised line pins the true side.
    #[test]
    fn a_window_line_parses_with_its_state() {
        let parsed = parse_list_windows(
            "12345|||Notes — Shopping|||4242|||10,20,800,600|||0|||1|||0\n\
             67890|||Calculator|||4243|||0,0,400,300|||1|||0|||0\n",
        );
        assert_eq!(parsed.len(), 2, "{parsed:?}");
        let w = &parsed[0];
        assert_eq!(w.id, "12345");
        assert_eq!(w.title, "Notes — Shopping");
        assert_eq!(w.pid, Some(4242));
        assert_eq!(w.bounds, Some(crate::Rect::new(10, 20, 800, 600)));
        assert!(w.minimized, "a taskbar window must read as minimised: {w:?}");
        assert!(!w.maximized);
        assert!(!w.focused);
        let c = &parsed[1];
        assert_eq!(c.title, "Calculator");
        assert!(!c.minimized, "a visible window must not read as minimised: {c:?}");
        assert!(c.focused);
    }

    /// A blank title is not a window; the script already filters it, and the
    /// parser must not turn that into a nameless record.
    #[test]
    fn a_blank_title_is_skipped() {
        let parsed = parse_list_windows("1|||   |||2|||0,0,1,1|||0|||0|||0\n");
        assert!(parsed.is_empty(), "{parsed:?}");
    }

    /// A short line is skipped rather than shifted: the fields before the title
    /// are machine-written, so a short line is not a window with a shorter
    /// title, it is output this parser does not understand.
    #[test]
    fn a_short_window_line_is_skipped() {
        let parsed = parse_list_windows("1|||Title|||2|||0,0,1,1|||0|||1\n");
        assert!(parsed.is_empty(), "{parsed:?}");
    }

    /// A partial bounds field is unknown, not a smaller rectangle. Reporting
    /// half of one would place the window somewhere it is not.
    #[test]
    fn partial_bounds_are_unknown() {
        let parsed = parse_list_windows("1|||Title|||2|||10,20,800|||0|||1|||0\n");
        assert_eq!(parsed.len(), 1, "{parsed:?}");
        assert_eq!(parsed[0].bounds, None, "three numbers is not a rectangle");
    }

    #[cfg(any(target_os = "windows", test))]
    fn native_test_desktop() -> VirtualDesktop {
        use crate::display::{DisplayGeometry, DisplayInfo};
        VirtualDesktop::from_geometry(DisplayGeometry::new(vec![
            DisplayInfo::new(-1920, 0, 1920, 1080).named("left"),
            DisplayInfo::new(0, 0, 2560, 1440).primary().named("main"),
        ]))
        .expect("virtual desktop")
    }

    #[cfg(any(target_os = "windows", test))]
    fn records_for(plan: &NativeInputPlan) -> Vec<crate::platform_windows::input::SendRecord> {
        plan.batch
            .scheduled_records()
            .into_iter()
            .map(|scheduled| scheduled.record)
            .collect()
    }

    #[test]
    fn native_error_prefixes_match_legacy_messages() {
        for (action, prefix) in [
            ("click", "Click failed"),
            ("double_click", "Double-click failed"),
            ("move", "Move failed"),
            ("scroll", "Scroll failed"),
            ("drag", "Drag failed"),
            ("type", "Type failed"),
            ("key", "Key press failed"),
        ] {
            assert_eq!(DesktopControlTool::native_error_prefix(action), prefix);
        }
    }

    /// Legacy button numbers map to the right SendInput buttons, and the
    /// batch moves then clicks the requested point.
    #[test]
    fn native_click_maps_button_numbers_and_multi_display_coordinates() {
        use crate::platform_windows::input::SendRecord;
        let desktop = native_test_desktop();

        let left = DesktopControlTool::native_input_plan(
            "click",
            &serde_json::json!({ "x": -100, "y": 40 }),
            &desktop,
        )
        .expect("left click");
        assert_eq!(left.semantic_action, "click");
        assert_eq!(left.rung, Rung::Pixel);
        assert_eq!(left.point, Some(Point::new(-100, 40)));
        let records = records_for(&left);
        assert!(matches!(records[0], SendRecord::MouseMoveAbsolute { .. }));
        assert_eq!(
            records[1],
            SendRecord::MouseButton {
                button: MouseButton::Left,
                down: true,
            }
        );
        assert_eq!(
            records[2],
            SendRecord::MouseButton {
                button: MouseButton::Left,
                down: false,
            }
        );

        let right = DesktopControlTool::native_input_plan(
            "click",
            &serde_json::json!({ "x": 1, "y": 2, "button": 3 }),
            &desktop,
        )
        .expect("right click");
        assert!(records_for(&right).contains(&SendRecord::MouseButton {
            button: MouseButton::Right,
            down: true,
        }));
        let middle = DesktopControlTool::native_input_plan(
            "click",
            &serde_json::json!({ "x": 1, "y": 2, "button": 2 }),
            &desktop,
        )
        .expect("middle click");
        assert!(records_for(&middle).contains(&SendRecord::MouseButton {
            button: MouseButton::Middle,
            down: true,
        }));
    }

    #[test]
    fn native_double_click_sends_two_button_pairs() {
        use crate::platform_windows::input::SendRecord;
        let desktop = native_test_desktop();
        let plan = DesktopControlTool::native_input_plan(
            "double_click",
            &serde_json::json!({ "x": 10, "y": 20 }),
            &desktop,
        )
        .expect("double click");
        assert_eq!(plan.semantic_action, "double_click");
        let downs = records_for(&plan)
            .into_iter()
            .filter(|record| {
                matches!(
                    record,
                    SendRecord::MouseButton {
                        button: MouseButton::Left,
                        down: true,
                    }
                )
            })
            .count();
        assert_eq!(downs, 2);
        assert!(plan.batch.validate_button_pairing().is_ok());
    }

    #[test]
    fn native_scroll_maps_directions_and_wheel_detents() {
        use crate::platform_windows::input::SendRecord;
        let desktop = native_test_desktop();
        for (direction, expected_delta, expected_horizontal) in [
            ("up", 360, false),
            ("down", -360, false),
            ("right", 360, true),
            ("left", -360, true),
        ] {
            let plan = DesktopControlTool::native_input_plan(
                "scroll",
                &serde_json::json!({ "x": 200, "y": 300, "direction": direction }),
                &desktop,
            )
            .expect("scroll");
            assert!(
                records_for(&plan).contains(&SendRecord::MouseWheel {
                    delta: expected_delta,
                    horizontal: expected_horizontal,
                }),
                "direction {direction} produced {:?}",
                records_for(&plan)
            );
        }
        let plan = DesktopControlTool::native_input_plan(
            "scroll",
            &serde_json::json!({ "direction": "up", "amount": 2 }),
            &desktop,
        )
        .expect("scroll amount");
        assert!(
            records_for(&plan).contains(&SendRecord::MouseWheel { delta: 240, horizontal: false })
        );
    }

    #[test]
    fn native_scroll_rejects_unknown_direction() {
        let desktop = native_test_desktop();
        let error = DesktopControlTool::native_input_plan(
            "scroll",
            &serde_json::json!({ "direction": "sideways" }),
            &desktop,
        )
        .expect_err("unknown direction");
        assert!(error.contains("Unknown scroll direction 'sideways'"), "{error}");
    }

    #[test]
    fn native_drag_downs_moves_then_releases_left_button() {
        use crate::platform_windows::input::SendRecord;
        let desktop = native_test_desktop();
        let plan = DesktopControlTool::native_input_plan(
            "drag",
            &serde_json::json!({ "from_x": 5, "from_y": 6, "to_x": 50, "to_y": 60 }),
            &desktop,
        )
        .expect("drag");
        let records = records_for(&plan);
        assert_eq!(records.len(), 4, "{records:?}");
        assert!(matches!(records[0], SendRecord::MouseMoveAbsolute { .. }));
        assert_eq!(
            records[1],
            SendRecord::MouseButton {
                button: MouseButton::Left,
                down: true,
            }
        );
        assert!(matches!(records[2], SendRecord::MouseMoveAbsolute { .. }));
        assert_eq!(
            records[3],
            SendRecord::MouseButton {
                button: MouseButton::Left,
                down: false,
            }
        );
        assert!(plan.batch.validate_button_pairing().is_ok());
    }

    #[test]
    fn native_type_is_literal_utf16_text_not_sendkeys_syntax() {
        use crate::platform_windows::input::SendRecord;
        let desktop = native_test_desktop();
        let text = "a+^%(){}~ \u{1F600}";
        let plan = DesktopControlTool::native_input_plan(
            "type",
            &serde_json::json!({ "text": text }),
            &desktop,
        )
        .expect("type");
        assert_eq!(plan.rung, Rung::Keyboard);
        let records = records_for(&plan);
        // Every UTF-16 code unit becomes one unicode down/up pair; the emoji
        // is a surrogate pair (2 units) and the SendKeys metacharacters are
        // ordinary text.
        let units: Vec<u16> = records
            .iter()
            .filter_map(|record| match record {
                SendRecord::Key {
                    unicode: true,
                    key_up: false,
                    scan,
                    ..
                } => Some(*scan),
                _ => None,
            })
            .collect();
        assert_eq!(units, text.encode_utf16().collect::<Vec<_>>());
        assert_eq!(records.len(), text.encode_utf16().count() * 2);
        assert_eq!(plan.success_message, format!("Typed: {text}"));
    }

    #[test]
    fn native_type_rejects_empty_text() {
        let desktop = native_test_desktop();
        let error = DesktopControlTool::native_input_plan(
            "type",
            &serde_json::json!({ "text": "" }),
            &desktop,
        )
        .expect_err("empty text");
        assert!(error.contains("text input is empty"), "{error}");
    }

    #[test]
    fn native_key_single_and_hotkey_expand_in_order() {
        use crate::platform_windows::input::SendRecord;
        let desktop = native_test_desktop();
        let enter = DesktopControlTool::native_input_plan(
            "key",
            &serde_json::json!({ "keys": ["enter"] }),
            &desktop,
        )
        .expect("single key");
        assert_eq!(enter.rung, Rung::Keyboard);
        assert_eq!(enter.semantic_action, "key_press");
        assert_eq!(
            records_for(&enter),
            vec![
                SendRecord::Key {
                    vk: 0x0D,
                    scan: 0,
                    extended: false,
                    key_up: false,
                    unicode: false,
                },
                SendRecord::Key {
                    vk: 0x0D,
                    scan: 0,
                    extended: false,
                    key_up: true,
                    unicode: false,
                },
            ]
        );

        let hotkey = DesktopControlTool::native_input_plan(
            "key",
            &serde_json::json!({ "keys": ["ctrl", "shift", "s"] }),
            &desktop,
        )
        .expect("hotkey");
        let vks: Vec<u16> = records_for(&hotkey)
            .iter()
            .filter_map(|record| match record {
                SendRecord::Key { vk, .. } => Some(*vk),
                _ => None,
            })
            .collect();
        assert_eq!(vks, vec![0x11, 0x10, b'S' as u16, b'S' as u16, 0x10, 0x11]);
    }

    #[test]
    fn native_key_rejects_empty_and_unknown_keys() {
        let desktop = native_test_desktop();
        let empty = DesktopControlTool::native_input_plan(
            "key",
            &serde_json::json!({ "keys": [] }),
            &desktop,
        )
        .expect_err("empty keys");
        assert!(empty.contains("at least one key"), "{empty}");
        let unknown = DesktopControlTool::native_input_plan(
            "key",
            &serde_json::json!({ "keys": ["not-a-key"] }),
            &desktop,
        )
        .expect_err("unknown key");
        assert!(unknown.contains("unknown key name"), "{unknown}");
    }

    #[test]
    fn native_pointer_actions_reject_points_outside_the_desktop() {
        let desktop = native_test_desktop();
        for (action, args) in [
            ("click", serde_json::json!({ "x": 99999, "y": 10 })),
            ("move", serde_json::json!({ "x": -99999, "y": 10 })),
            ("scroll", serde_json::json!({ "x": 0, "y": 99999, "direction": "down" })),
            (
                "drag",
                serde_json::json!({ "from_x": 0, "from_y": 0, "to_x": 0, "to_y": -99999 }),
            ),
        ] {
            let error = DesktopControlTool::native_input_plan(action, &args, &desktop)
                .expect_err("outside desktop must refuse");
            assert!(error.contains("outside the virtual desktop"), "{action}: {error}");
        }
    }

    #[test]
    fn native_coordinates_reject_values_beyond_i32() {
        let desktop = native_test_desktop();
        let error = DesktopControlTool::native_input_plan(
            "click",
            &serde_json::json!({ "x": 3_000_000_000i64, "y": 0 }),
            &desktop,
        )
        .expect_err("out of i32 range");
        assert!(error.contains("outside the 32-bit coordinate range"), "{error}");
    }

    #[test]
    fn native_success_result_keeps_legacy_message_and_carries_evidence() {
        let desktop = native_test_desktop();
        let plan = DesktopControlTool::native_input_plan(
            "move",
            &serde_json::json!({ "x": 10, "y": 20 }),
            &desktop,
        )
        .expect("move");
        let evidence = ActionEvidence::new(Rung::Pixel, ActionEffect::Unverifiable)
            .with_delivery(DeliveryDisposition::DeliveredUnverified)
            .with_native_backend("sendinput")
            .with_dispatched(true);
        let result =
            ActionResult::success("native input complete (3/3 accepted, cleanup not_needed)")
                .with_data(serde_json::json!({
                    "native_backend": "sendinput",
                    "disposition": "complete",
                    "accepted": { "requested": 3, "accepted": 3 },
                }))
                .with_evidence(evidence.clone());
        let tool_result = DesktopControlTool::native_input_tool_result(&plan, result);
        assert!(tool_result.success);
        assert_eq!(tool_result.output, "Moved the pointer to 10, 20");
        let data = tool_result.data.expect("data");
        assert_eq!(data["action"], "move");
        assert_eq!(data["semantic_action"], "pointer_move");
        assert_eq!(data["backend_path"], "native");
        assert_eq!(data["rung"], "pixel");
        assert_eq!(data["native_backend"], "sendinput");
        assert_eq!(data["accepted"]["accepted"], 3);
        assert_eq!(data["delivered"], "delivered_unverified");
        assert_eq!(data["evidence"]["effect"], "unverifiable");
    }

    #[test]
    fn native_refusal_result_prefixes_legacy_error_and_attaches_evidence() {
        let desktop = native_test_desktop();
        let plan = DesktopControlTool::native_input_plan(
            "click",
            &serde_json::json!({ "x": 10, "y": 20 }),
            &desktop,
        )
        .expect("click");
        let refusal = PreflightRefusal::new(
            crate::PreflightRefusalCode::SecureDesktop,
            "the secure desktop is active",
        );
        let result = DesktopControlTool::native_preflight_refusal_result(&plan, &refusal);
        assert!(!result.success);
        let error = result.error.expect("error");
        assert!(error.starts_with("Click failed: refused:"), "{error}");
        assert!(error.contains("secure_desktop"), "{error}");
        let data = result.data.expect("data");
        assert_eq!(data["refusal"]["code"], "secure_desktop");
        assert_eq!(data["effect"], "refused");
        assert_eq!(data["delivered"], "not_delivered");
        assert_eq!(data["dispatched"], false);
    }
}
