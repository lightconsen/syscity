//! Windows screenshot tool: native compositor capture by default, legacy
//! PowerShell + .NET only behind the explicit rollback switch.

use async_trait::async_trait;
use base64::Engine;
use serde_json::Value;
use tokio::process::Command;
use tokio::time::{timeout, Duration};
use tracing::{info, warn};

use crate::platform_tools::{create_schema, Tool, ToolContext, ToolExecutionResult};

/// Take screenshots on Windows.
///
/// The default path uses the native capture service (screen pixels with region
/// and cursor metadata); `SYSCITY_WINDOWS_NATIVE_CAPTURE=0` selects the legacy
/// PowerShell + .NET `System.Drawing` capture. Native capture falls back to the
/// legacy path only when the native runtime reports an unsupported desktop
/// environment and no capture backend was explicitly forced.
#[derive(Debug)]
pub struct ScreenshotTool;

impl Default for ScreenshotTool {
    fn default() -> Self {
        Self::new()
    }
}

impl ScreenshotTool {
    pub fn new() -> Self {
        Self
    }

    /// The PowerShell that takes one capture, and nothing else.
    ///
    /// A region wins over a window when both are given: the region is the more
    /// specific request, and a caller that named both meant the smaller
    /// rectangle. Extracted from `execute` so a test can read the script — the
    /// defect this replaces was a region the tool never mentioned, which no
    /// test on a machine without Windows could see otherwise.
    fn capture_script(args: &Value, destination: &str) -> String {
        let path = destination.replace("'", "''");
        let window = args.get("window").and_then(|v| v.as_str());
        if let Some((x, y, width, height)) = crate::platform_common::screenshot_region(args) {
            // `CopyFromScreen` takes a source rectangle directly, so the crop
            // costs nothing extra and the bytes are the screen's own pixels.
            return format!(
                r#"
Add-Type -AssemblyName System.Drawing
$bounds = New-Object System.Drawing.Rectangle({x}, {y}, {width}, {height})
$bmp = New-Object System.Drawing.Bitmap({width}, {height})
$g = [System.Drawing.Graphics]::FromImage($bmp)
$g.CopyFromScreen($bounds.Location, [System.Drawing.Point]::Empty, $bounds.Size)
$bmp.Save('{path}')
$g.Dispose()
$bmp.Dispose()
"#
            );
        }
        if let Some(win_title) = window {
            return format!(
                r#"
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
Add-Type @"
using System;
using System.Runtime.InteropServices;
public class WinRect {{
    public struct RECT {{ public int Left; public int Top; public int Right; public int Bottom; }}
    [DllImport("user32.dll")]
    public static extern bool GetWindowRect(IntPtr hWnd, out RECT rect);
}}
"@
$proc = Get-Process | Where-Object {{ $_.MainWindowTitle -like '*{title}*' }} | Select-Object -First 1
if ($proc -eq $null -or $proc.MainWindowHandle -eq 0) {{ Write-Error "Window not found"; exit 1 }}
$rect = New-Object WinRect+RECT
if (-not [WinRect]::GetWindowRect($proc.MainWindowHandle, [ref]$rect)) {{ Write-Error "Cannot read window bounds"; exit 1 }}
$w = $rect.Right - $rect.Left
$h = $rect.Bottom - $rect.Top
if ($w -le 0 -or $h -le 0) {{ Write-Error "Invalid window bounds"; exit 1 }}
$bmp = New-Object System.Drawing.Bitmap($w, $h)
$g = [System.Drawing.Graphics]::FromImage($bmp)
$g.CopyFromScreen($rect.Left, $rect.Top, 0, 0, (New-Object System.Drawing.Size($w, $h)))
$bmp.Save('{path}')
$g.Dispose()
$bmp.Dispose()
"#,
                title = win_title.replace("'", "''"),
            );
        }
        format!(
            r#"
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
$bounds = [System.Windows.Forms.Screen]::PrimaryScreen.Bounds
$bmp = New-Object System.Drawing.Bitmap($bounds.Width, $bounds.Height)
$g = [System.Drawing.Graphics]::FromImage($bmp)
$g.CopyFromScreen($bounds.Location, [System.Drawing.Point]::Empty, $bounds.Size)
$bmp.Save('{path}')
$g.Dispose()
$bmp.Dispose()
"#
        )
    }

    #[cfg(any(target_os = "windows", test))]
    fn requested_region(args: &Value) -> std::result::Result<Option<crate::types::Rect>, String> {
        let Some((x, y, width, height)) = crate::platform_common::screenshot_region(args) else {
            return Ok(None);
        };
        let x = i32::try_from(x).map_err(|_| format!("region x {x} is outside i32 range"))?;
        let y = i32::try_from(y).map_err(|_| format!("region y {y} is outside i32 range"))?;
        let width = u32::try_from(width)
            .map_err(|_| format!("region width {width} is outside u32 range"))?;
        let height = u32::try_from(height)
            .map_err(|_| format!("region height {height} is outside u32 range"))?;
        Ok(Some(crate::types::Rect::new(x, y, width, height)))
    }

    fn flag(args: &Value, name: &str) -> bool {
        args.get(name).and_then(Value::as_bool).unwrap_or(false)
    }

    /// Errors that mean the desktop environment cannot run native capture at
    /// all. Explicitly forcing a backend disables fallback: the caller asked
    /// for that backend and must see its failure rather than a silent switch.
    #[cfg(any(target_os = "windows", test))]
    fn native_fallback_eligible(
        error: &crate::platform_windows::capture::CaptureError,
        forced_backend: bool,
    ) -> bool {
        if forced_backend {
            return false;
        }
        matches!(
            error,
            crate::platform_windows::capture::CaptureError::GeometryUnknown
                | crate::platform_windows::capture::CaptureError::BackendUnavailable(_)
        )
    }

    #[cfg(target_os = "windows")]
    fn native_screenshot_result(
        captured: &crate::platform_windows::capture::CaptureResult,
        fresh: bool,
    ) -> ToolExecutionResult {
        let metadata = &captured.metadata;
        let b64 = base64::engine::general_purpose::STANDARD.encode(&captured.png);
        let data_url = format!("data:image/png;base64,{}", b64);
        let data = serde_json::json!({
            "image_base64": b64,
            "data_url": data_url,
            "format": "png",
            "size": captured.png.len(),
            "width": metadata.width,
            "height": metadata.height,
            "capture_backend": metadata.backend.as_str(),
            "backend_path": "native",
            "region": metadata.region,
            "display_id": metadata.display_id,
            "display_scale": metadata.display_scale,
            "scale": metadata.display_scale,
            "include_cursor": metadata.cursor.included,
            "cursor": {
                "included": metadata.cursor.included,
                "position_known": metadata.cursor.position_known,
                "x": metadata.cursor.x,
                "y": metadata.cursor.y,
                "visible": metadata.cursor.visible,
            },
            "capture_seq": metadata.capture_seq,
            "captured_at_ms": metadata.captured_at_ms,
            "coordinate_space_known": metadata.coordinate_space_known,
            "fresh": fresh,
        });
        ToolExecutionResult::success(format!(
            "Screenshot captured ({} bytes, base64: {}...)",
            captured.png.len(),
            &data_url[..data_url.len().min(80)]
        ))
        .with_data(data)
    }

    fn native_capture_error(error: impl std::fmt::Display) -> ToolExecutionResult {
        let detail = error.to_string();
        ToolExecutionResult::error(format!("Native screenshot failed: {detail}")).with_data(
            serde_json::json!({
                "capture_backend": "native",
                "backend_path": "native",
                "error": detail,
            }),
        )
    }

    #[cfg(target_os = "windows")]
    async fn try_native_capture(&self, args: &Value) -> Option<crate::Result<ToolExecutionResult>> {
        let switches = crate::platform_windows::env::WindowsNativeSwitches::from_env();
        if !switches.native_capture {
            return None;
        }
        let include_cursor = Self::flag(args, "include_cursor");
        let fresh = Self::flag(args, "fresh");
        let region = match Self::requested_region(args) {
            Ok(region) => region,
            Err(error) => {
                return Some(Ok(Self::native_capture_error(format!("invalid region: {error}"))));
            }
        };
        let runtime = match crate::platform_windows::runtime::shared_windows_runtime() {
            Ok(runtime) => runtime,
            Err(error) => {
                if switches.capture_backend.is_some() || include_cursor {
                    return Some(Ok(Self::native_capture_error(format!(
                        "native runtime unavailable: {error}"
                    ))));
                }
                warn!(
                    "Native Windows runtime unavailable ({error}); falling back to legacy PowerShell capture"
                );
                return None;
            }
        };
        let window = args.get("window").and_then(Value::as_str);
        let result = match (region, window) {
            (Some(region), _) => runtime.capture(Some(region), include_cursor, fresh),
            (None, Some(title)) => runtime.capture_window(title, include_cursor, fresh),
            (None, None) => runtime.capture(None, include_cursor, fresh),
        };
        match result {
            Ok(captured) => Some(Ok(Self::native_screenshot_result(&captured, fresh))),
            Err(error)
                if Self::native_fallback_eligible(&error, switches.capture_backend.is_some()) =>
            {
                if include_cursor {
                    return Some(Ok(Self::native_capture_error(format!(
                        "{}; include_cursor is unavailable in legacy PowerShell capture",
                        error.detail()
                    ))));
                }
                warn!(
                    "Native Windows capture unavailable ({}); falling back to legacy PowerShell capture",
                    error.detail()
                );
                None
            }
            Err(error) => Some(Ok(Self::native_capture_error(error.detail()))),
        }
    }

    async fn execute_legacy(
        &self,
        args: Value,
        context: &ToolContext,
    ) -> crate::Result<ToolExecutionResult> {
        let include_cursor = Self::flag(&args, "include_cursor");
        if include_cursor {
            return Ok(Self::native_capture_error(
                "include_cursor requires native Windows capture; the legacy PowerShell path cannot composite the cursor",
            ));
        }
        let screenshot_dir = context.workspace_root().join("files");
        if let Err(e) = tokio::fs::create_dir_all(&screenshot_dir).await {
            warn!("Failed to create screenshot directory '{}': {}", screenshot_dir.display(), e);
        }
        let temp_path =
            screenshot_dir.join(format!("screenshot_{}.png", crate::paths::ms_timestamp()));
        let temp_str = temp_path.to_string_lossy();

        info!("Taking legacy PowerShell Windows screenshot: {}", temp_str);

        // A region was silently ignored here: the adapter has always sent one,
        // and the copy below only ever captured `PrimaryScreen.Bounds`. That
        // parse now happens inside `capture_script`, so the two cannot drift.
        let ps_script = Self::capture_script(&args, &temp_str);

        let result = timeout(
            Duration::from_secs(15),
            Command::new("powershell")
                .args([
                    "-NoProfile",
                    "-ExecutionPolicy",
                    "Bypass",
                    "-Command",
                    &ps_script,
                ])
                .output(),
        )
        .await;

        match result {
            Ok(Ok(output)) if output.status.success() => {
                let encoded_path =
                    crate::screenshot_encoder::maybe_encode_screenshot(&temp_path).await;
                let format = if encoded_path
                    .extension()
                    .map(|e| e == "jpg")
                    .unwrap_or(false)
                {
                    "jpeg"
                } else {
                    "png"
                };

                let bytes = tokio::fs::read(&encoded_path).await.map_err(|e| {
                    crate::platform_tools::context_error(
                        format!("Failed to read screenshot: {}", encoded_path.display()),
                        e,
                    )
                })?;
                let (width, height) = crate::platform_common::image_dimensions(&bytes);

                if let Err(e) = tokio::fs::remove_file(&temp_path).await {
                    tracing::warn!("Failed to cleanup temp file '{}': {}", temp_path.display(), e);
                }
                if encoded_path != temp_path {
                    if let Err(e) = tokio::fs::remove_file(&encoded_path).await {
                        tracing::warn!(
                            "Failed to cleanup temp file '{}': {}",
                            encoded_path.display(),
                            e
                        );
                    }
                }

                let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
                let data_url = format!("data:image/{};base64,{}", format, b64);

                Ok(ToolExecutionResult::success(format!(
                    "Screenshot captured ({} bytes, base64: {}...)",
                    bytes.len(),
                    &data_url[..data_url.len().min(80)]
                ))
                .with_data(serde_json::json!({
                    "image_base64": b64,
                    "data_url": data_url,
                    "format": format,
                    "size": bytes.len(),
                    "width": width,
                    "height": height,
                    "capture_backend": "powershell",
                    "backend_path": "legacy",
                    "include_cursor": false,
                    "fresh": true
                })))
            }
            Ok(Ok(output)) => {
                let stderr = String::from_utf8_lossy(&output.stderr);
                warn!("PowerShell screenshot failed: {}", stderr);
                Ok(ToolExecutionResult::error(format!("Screenshot failed: {}", stderr)))
            }
            Ok(Err(e)) => {
                Ok(ToolExecutionResult::error(format!("Failed to run PowerShell: {}", e)))
            }
            Err(_) => Ok(ToolExecutionResult::error("Screenshot timed out".to_string())),
        }
    }
}

#[async_trait]
impl Tool for ScreenshotTool {
    fn name(&self) -> &str {
        "windows_screenshot"
    }

    fn description(&self) -> &str {
        "Take a screenshot on Windows. Returns a base64-encoded image. Uses native Windows \
         capture by default; the legacy PowerShell + .NET System.Drawing path is available \
         with SYSCITY_WINDOWS_NATIVE_CAPTURE=0."
    }

    fn capabilities(&self) -> crate::platform_tools::ToolCapabilities {
        crate::platform_tools::capabilities::observe(&["computer", "windows", "screenshot"])
    }

    fn parameters_schema(&self) -> Value {
        create_schema(
            "Take a screenshot",
            serde_json::json!({
                "window": {
                    "type": "string",
                    "description": "Optional window title to capture instead of full screen"
                },
                "region": {
                    "type": "object",
                    "description": "Optional region to capture, as {\"x\", \"y\", \"width\", \
                                    \"height\"} in screen points",
                    "properties": {
                        "x": { "type": "integer" },
                        "y": { "type": "integer" },
                        "width": { "type": "integer" },
                        "height": { "type": "integer" }
                    },
                    "required": ["x", "y", "width", "height"]
                },
                "include_cursor": {
                    "type": "boolean",
                    "description": "Composite the cursor into the capture when supported"
                },
                "fresh": {
                    "type": "boolean",
                    "description": "Bypass any cached frame and capture the current desktop"
                }
            }),
            Vec::<String>::new(),
        )
    }

    async fn execute(
        &self,
        args: Value,
        context: &ToolContext,
    ) -> crate::Result<ToolExecutionResult> {
        #[cfg(target_os = "windows")]
        if let Some(result) = self.try_native_capture(&args).await {
            return result;
        }
        self.execute_legacy(args, context).await
    }

    fn is_available(&self, _context: &ToolContext) -> bool {
        cfg!(target_os = "windows")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_screenshot_tool_creation() {
        let tool = ScreenshotTool::new();
        assert_eq!(tool.name(), "windows_screenshot");
    }

    /// A region becomes a bitmap of that region, not of the screen.
    ///
    /// The tool used to take `PrimaryScreen.Bounds` whatever it was asked for,
    /// so a close-up was a full-screen picture the caller then mapped as if it
    /// were a crop. The script is where that is visible from a non-Windows
    /// machine.
    #[test]
    fn a_region_is_copied_as_that_rectangle() {
        let args = serde_json::json!({
            "region": { "x": 100, "y": 50, "width": 300, "height": 200 }
        });
        let script = ScreenshotTool::capture_script(&args, "C:\\out.png");
        assert!(
            script.contains("Rectangle(100, 50, 300, 200)"),
            "the source rectangle must be the requested one: {script}"
        );
        assert!(
            script.contains("Bitmap(300, 200)"),
            "the buffer must be the region's size, not the screen's: {script}"
        );
        assert!(
            !script.contains("PrimaryScreen.Bounds"),
            "a close-up must not fall back to the whole screen: {script}"
        );
    }

    /// A region outranks a window when both are named.
    #[test]
    fn a_region_wins_over_a_window() {
        let args = serde_json::json!({
            "window": "Untitled",
            "region": { "x": 0, "y": 0, "width": 10, "height": 10 }
        });
        let script = ScreenshotTool::capture_script(&args, "C:\\o.png");
        assert!(script.contains("Rectangle(0, 0, 10, 10)"), "{script}");
        assert!(!script.contains("Untitled"), "{script}");
    }

    /// A window request reads the window's real rectangle and copies it; the
    /// old script built an unused handle expression and fell back to the full
    /// screen while reporting a window capture.
    #[test]
    fn a_window_capture_reads_its_rectangle() {
        let args = serde_json::json!({"window": "Calculator"});
        let script = ScreenshotTool::capture_script(&args, "C:\\o.png");
        assert!(script.contains("GetWindowRect"), "{script}");
        assert!(script.contains("CopyFromScreen($rect.Left, $rect.Top"), "{script}");
        assert!(!script.contains("Fallback: screenshot full screen"), "{script}");
    }

    /// With neither, the whole screen is copied — unchanged behaviour.
    #[test]
    fn no_region_and_no_window_is_the_whole_screen() {
        let script = ScreenshotTool::capture_script(&serde_json::json!({}), "C:\\o.png");
        assert!(script.contains("PrimaryScreen.Bounds"), "{script}");
    }

    #[test]
    fn native_region_accepts_negative_origins_and_rejects_overflow() {
        let region = ScreenshotTool::requested_region(&serde_json::json!({
            "region": { "x": -1920, "y": 50, "width": 800, "height": 600 }
        }))
        .expect("valid region");
        assert_eq!(region, Some(crate::types::Rect::new(-1920, 50, 800, 600)));
        assert_eq!(
            ScreenshotTool::requested_region(&serde_json::json!({})).expect("no region"),
            None
        );
        let overflow = ScreenshotTool::requested_region(&serde_json::json!({
            "region": { "x": 3_000_000_000i64, "y": 0, "width": 10, "height": 10 }
        }))
        .expect_err("x out of range");
        assert!(overflow.contains("outside i32 range"), "{overflow}");
        let width = ScreenshotTool::requested_region(&serde_json::json!({
            "region": { "x": 0, "y": 0, "width": 5_000_000_000i64, "height": 10 }
        }))
        .expect_err("width out of range");
        assert!(width.contains("outside u32 range"), "{width}");
    }

    #[test]
    fn native_capture_falls_back_only_for_unsupported_environment() {
        use crate::platform_windows::capture::CaptureError;
        assert!(ScreenshotTool::native_fallback_eligible(&CaptureError::GeometryUnknown, false));
        assert!(ScreenshotTool::native_fallback_eligible(
            &CaptureError::BackendUnavailable("no capture backend".to_string()),
            false
        ));
        assert!(
            !ScreenshotTool::native_fallback_eligible(
                &CaptureError::BackendUnavailable("forced backend failed".to_string()),
                true
            ),
            "a caller-forced backend must surface its failure"
        );
        assert!(!ScreenshotTool::native_fallback_eligible(
            &CaptureError::TargetNotFound("minimized".to_string()),
            false
        ));
        assert!(!ScreenshotTool::native_fallback_eligible(
            &CaptureError::InvalidDimensions,
            false
        ));
    }
}
