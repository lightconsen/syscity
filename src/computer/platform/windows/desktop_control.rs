//! Windows desktop control tool using PowerShell + .NET SendKeys /
//! UIAutomation.

use async_trait::async_trait;
use serde_json::Value;
use tokio::process::Command;
use tokio::time::{timeout, Duration};
use tracing::info;

use crate::tools::{create_schema, Tool, ToolContext, ToolExecutionResult};

/// Desktop control tool for Windows via PowerShell.
///
/// Uses .NET SendKeys for input and Get-Process / UIAutomation for window
/// inspection and activation.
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
        "Control the Windows desktop using PowerShell. Supports click, type, key presses, window \
         inspection, and window activation. Input goes to the live session: it moves the real \
         pointer and types into whatever holds focus, so on a desktop someone is using, say what \
         you intend and ask before acting."
    }

    fn capabilities(&self) -> crate::tools::sdk::ToolCapabilities {
        crate::computer::platform::capabilities::desktop_input(&["computer", "desktop", "windows"])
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
        let _target = crate::tools::target_lock::TargetLocks::global()
            .lock_across_processes(crate::tools::target_lock::DESKTOP)
            .await;
        let action = args
            .get("action")
            .and_then(|v| v.as_str())
            .unwrap_or("inspect");
        info!("Windows desktop control action: {}", action);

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
                    .map(|k| match crate::computer::canonical_key(k) {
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
fn parse_list_windows(output: &str) -> Vec<crate::computer::WindowInfo> {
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
            Some(crate::computer::WindowInfo {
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
fn parse_bounds(bounds: &str) -> Option<crate::computer::Rect> {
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
    Some(crate::computer::Rect::new(x, y, width, height))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_desktop_control_tool_creation() {
        let tool = DesktopControlTool::new();
        assert_eq!(tool.name(), "windows_desktop_control");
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
        assert_eq!(w.bounds, Some(crate::computer::Rect::new(10, 20, 800, 600)));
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
}
