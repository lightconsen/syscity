//! macOS screenshot tool using ScreenCaptureKit with `screencapture` fallback.

use async_trait::async_trait;
use base64::Engine;
use serde_json::Value;
use tracing::{info, warn};

use crate::platform_macos::capture::{capture, CaptureFormat, CaptureRequest};
use crate::platform_macos::permissions;
use crate::platform_tools::{create_schema, Tool, ToolContext, ToolExecutionResult};

/// Take screenshots on macOS, preferring ScreenCaptureKit and falling back to
/// `screencapture` only when the native path is unavailable.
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

    /// Extract image dimensions from raw PNG or JPEG bytes by parsing headers.
    ///
    /// Delegates to the shared reader so the size reported here and the size
    /// the adapter derives agree by construction — two parsers that both
    /// "work" can still disagree on a payload one of them mishandles.
    fn image_dimensions(data: &[u8]) -> (u32, u32) {
        crate::platform_common::image_dimensions(data)
    }

    /// The legacy argv `screencapture` receives if a native capture is
    /// unsupported and the capture service falls back.
    ///
    /// This joins the tool's argument parser with the shared legacy argument
    /// builder so a test can assert the whole path rather than two halves.
    /// Window titles are resolved against the live window list elsewhere; this
    /// test helper accepts numeric IDs.
    #[cfg(test)]
    fn invocation_arguments(args: &Value, destination: &std::path::Path) -> Vec<String> {
        let request = Self::capture_request(args).expect("valid screenshot tool args");
        let window_number = request.window.as_deref().map(|selector| {
            selector
                .trim()
                .strip_prefix('#')
                .unwrap_or(selector.trim())
                .parse::<u64>()
                .expect("test helper expects a numeric window ID")
        });
        crate::platform_macos::capture::legacy_capture_arguments(
            &request,
            window_number,
            destination,
        )
    }

    /// The region to crop to, in `screencapture -R`'s `x,y,width,height` form.
    ///
    /// The shape rules live in [`crate::platform_common::screenshot_region`],
    /// shared with the other platforms' tools, so a region cannot mean one thing
    /// to the macOS tool and another to the x11 one.
    #[cfg(test)]
    fn region_argument(args: &Value) -> Option<String> {
        crate::platform_common::screenshot_region_commas(args)
    }

    /// Parse the tool's structured `region` into a capture rectangle.
    ///
    /// A supplied but malformed region is an error: silently capturing the
    /// whole screen would hand a caller a full-screen image it will map as a
    /// close-up. An absent or null region means the whole display.
    fn capture_region(args: &Value) -> Result<Option<crate::types::Rect>, String> {
        match args.get("region") {
            None | Some(Value::Null) => Ok(None),
            Some(_) => {
                let (x, y, width, height) = crate::platform_common::screenshot_region(args)
                    .ok_or_else(|| {
                        "`region` must be {x, y, width, height} with positive width and \
                         height (or \"x,y,width,height\")"
                            .to_string()
                    })?;
                let x = i32::try_from(x).map_err(|_| format!("region x {x} is out of range"))?;
                let y = i32::try_from(y).map_err(|_| format!("region y {y} is out of range"))?;
                let width = u32::try_from(width)
                    .map_err(|_| format!("region width {width} is out of range"))?;
                let height = u32::try_from(height)
                    .map_err(|_| format!("region height {height} is out of range"))?;
                Ok(Some(crate::types::Rect::new(x, y, width, height)))
            }
        }
    }

    /// Parse the tool's optional display number (1-based, 1 = main display).
    fn capture_display(args: &Value) -> Result<Option<u32>, String> {
        let Some(value) = args.get("display").filter(|v| !v.is_null()) else {
            return Ok(None);
        };
        let parsed = match value {
            Value::Number(number) => number
                .as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .ok_or_else(|| "`display` must be a positive integer".to_string())?,
            Value::String(text) => {
                let trimmed = text.trim();
                if trimmed.is_empty() {
                    return Ok(None);
                }
                trimmed
                    .parse::<u32>()
                    .map_err(|_| format!("`display` must be a positive integer, got {text:?}"))?
            }
            other => return Err(format!("`display` must be a positive integer, got {other}")),
        };
        if parsed == 0 {
            return Err("`display` numbers start at 1 (the main display)".to_string());
        }
        Ok(Some(parsed))
    }

    /// Parse the optional window selector: a `CGWindowID` (`"123"` or `"#123"`)
    /// or a unique on-screen window title. An empty string means no window
    /// target (kept for callers that send the field as an empty placeholder).
    fn capture_window(args: &Value) -> Result<Option<String>, String> {
        let Some(value) = args.get("window").filter(|v| !v.is_null()) else {
            return Ok(None);
        };
        let selector = match value {
            Value::String(text) => {
                let trimmed = text.trim();
                if trimmed.is_empty() {
                    return Ok(None);
                }
                trimmed.to_string()
            }
            Value::Number(number) => {
                let id = number
                    .as_u64()
                    .filter(|id| *id > 0)
                    .ok_or_else(|| "`window` ID must be a positive integer".to_string())?;
                id.to_string()
            }
            other => {
                return Err(format!(
                    "`window` must be a CGWindowID or window title string, got {other}"
                ));
            }
        };
        Ok(Some(selector))
    }

    /// Parse the whole tool invocation into one validated capture request.
    /// Window targets are mutually exclusive with `display` and `region`.
    fn capture_request(args: &Value) -> Result<CaptureRequest, String> {
        let region = Self::capture_region(args)?;
        let display = Self::capture_display(args)?;
        let window = Self::capture_window(args)?;
        if window.is_some() && (display.is_some() || region.is_some()) {
            return Err(
                "`window` cannot be combined with `display` or `region`; pass only the window \
                 selector"
                    .to_string(),
            );
        }
        Ok(CaptureRequest {
            display,
            window,
            region,
            include_cursor: true,
            format: CaptureFormat::Png,
        })
    }
}

#[async_trait]
impl Tool for ScreenshotTool {
    fn name(&self) -> &str {
        "macos_screenshot"
    }

    fn description(&self) -> &str {
        "Take a screenshot on macOS using ScreenCaptureKit (with a `screencapture` fallback). \
         Returns a base64-encoded PNG image. Use when you need to visually verify the current \
         screen state."
    }

    fn capabilities(&self) -> crate::platform_tools::ToolCapabilities {
        crate::platform_tools::capabilities::observe(&["computer", "macos", "screenshot"])
    }

    fn parameters_schema(&self) -> Value {
        create_schema(
            "Take a screenshot",
            serde_json::json!({
                "display": {
                    "type": "integer",
                    "description": "Display number to capture (default: main display)",
                    "default": 1
                },
                "window": {
                    "type": "string",
                    "description": "Optional window target: a CGWindowID (for example \
                                    \"123\" or \"#123\") or a unique on-screen window title. \
                                    Captures the window's own bounds at the display scale and \
                                    refuses completely occluded or ambiguous/off-screen \
                                    windows. Mutually exclusive with `display` and `region`."
                },
                "region": {
                    "type": "object",
                    "description": "Optional region to capture, as {\"x\", \"y\", \"width\", \
                                    \"height\"} in screen points. The capture is cropped on the \
                                    display (or by `screencapture -R` on the legacy path), so \
                                    the pixels are the screen's own resolution rather than a \
                                    zoom of the full screen.",
                    "properties": {
                        "x": { "type": "integer" },
                        "y": { "type": "integer" },
                        "width": { "type": "integer" },
                        "height": { "type": "integer" }
                    },
                    "required": ["x", "y", "width", "height"]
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
        let request = match Self::capture_request(&args) {
            Ok(request) => request,
            Err(message) => return Ok(ToolExecutionResult::error(message)),
        };
        let _t0 = std::time::Instant::now();

        // ── Determine output path ───────────────────────────────────────
        // Save in workspace/files/ for temporary files.
        let screenshot_dir = context.workspace_root().join("files");
        tokio::fs::create_dir_all(&screenshot_dir)
            .await
            .map_err(|e| {
                crate::platform_tools::context_error(
                    format!("Failed to create screenshot dir: {}", screenshot_dir.display()),
                    e,
                )
            })?;

        let final_path =
            screenshot_dir.join(format!("screenshot_{}.png", crate::paths::ms_timestamp()));

        info!(
            display_number = ?request.display,
            capture_region = ?request.region,
            capture_window = ?request.window,
            "Taking screenshot via macOS capture service"
        );

        let frame = match capture(request).await {
            Ok(frame) => frame,
            Err(error) => {
                warn!(error = %error, "macOS screenshot capture failed");
                let mut data = serde_json::json!({
                    "macos_permissions": permissions::permission_status(),
                });
                if let Some(map) = data.as_object_mut() {
                    match &error {
                        crate::ComputerError::PermissionMissing { kind } => {
                            map.insert(
                                "permission_kind".to_string(),
                                serde_json::json!(kind.as_str()),
                            );
                            map.insert("needs_permission".to_string(), serde_json::json!(true));
                        }
                        crate::ComputerError::ScreenRecordingDenied => {
                            map.insert(
                                "permission_kind".to_string(),
                                serde_json::json!("screen_recording"),
                            );
                            map.insert("needs_permission".to_string(), serde_json::json!(true));
                        }
                        crate::ComputerError::Timeout => {
                            map.insert("timeout".to_string(), serde_json::json!(true));
                        }
                        crate::ComputerError::BlankScreen(_) => {
                            map.insert("blank_screen".to_string(), serde_json::json!(true));
                        }
                        _ => {}
                    }
                }
                return Ok(ToolExecutionResult::error(error.to_string()).with_data(data));
            }
        };

        // Keep the full-resolution frame: no sips/ImageMagick pass that would
        // resize it or add a child process. The geometry returned here is the
        // pixels the caller can map back through `scale`.
        tokio::fs::write(&final_path, &frame.bytes)
            .await
            .map_err(|e| {
                crate::platform_tools::context_error(
                    format!("Failed to write screenshot: {}", final_path.display()),
                    e,
                )
            })?;

        let (width, height) = Self::image_dimensions(&frame.bytes);
        if width == 0 || height == 0 {
            return Ok(ToolExecutionResult::error(
                "capture produced bytes with unrecognized image dimensions".to_string(),
            ));
        }
        let format = frame.format.as_str();
        let b64 = base64::engine::general_purpose::STANDARD.encode(&frame.bytes);
        let data_url = format!("data:{};base64,{}", frame.format.mime_type(), b64);

        info!(
            backend = frame.backend.as_str(),
            duration_ms = frame.duration_ms,
            elapsed_ms = _t0.elapsed().as_millis() as u64,
            width,
            height,
            size = frame.bytes.len(),
            "Screenshot tool completed"
        );

        Ok(ToolExecutionResult::success(format!(
            "Screenshot captured ({}x{}, {} bytes, file: {})",
            width,
            height,
            frame.bytes.len(),
            final_path.display(),
        ))
        .with_data(serde_json::json!({
            "image_base64": b64,
            "data_url": data_url,
            "file_path": final_path.to_string_lossy().to_string(),
            "width": width,
            "height": height,
            "format": format,
            "size": frame.bytes.len(),
            "backend": frame.backend.as_str(),
            "display_id": frame.display_id,
            "display_bounds": frame.display_bounds,
            "scale": frame.scale,
            "duration_ms": frame.duration_ms,
            "window": frame.window,
            "macos_permissions": permissions::permission_status()
        })))
    }

    fn is_available(&self, _context: &ToolContext) -> bool {
        cfg!(target_os = "macos")
    }

    fn skip_content_filter(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_screenshot_tool_creation() {
        let tool = ScreenshotTool::new();
        assert_eq!(tool.name(), "macos_screenshot");
        assert!(tool.description().contains("screenshot"));
    }

    #[tokio::test]
    async fn test_screenshot_timing_direct() {
        let status = permissions::permission_status();
        if !status.screen_recording {
            eprintln!(
                "[LIVE SKIP] test_screenshot_timing_direct skipped: Screen Recording is not \
                 granted (status={status:?}). Grant it in System Settings → Privacy & Security → \
                 Screen Recording for the terminal/host running tests, restart it, and re-run."
            );
            return;
        }
        let tool = ScreenshotTool::new();
        let ctx = ToolContext::default();

        let _t = std::time::Instant::now();
        let result = tool.execute(serde_json::json!({}), &ctx).await;
        let elapsed = _t.elapsed();
        eprintln!("[TIMING_TEST] ScreenshotTool::execute() took {:?}", elapsed);
        assert!(result.is_ok(), "screenshot should succeed: {:?}", result.err());
        let r = result.unwrap();
        assert!(r.success, "screenshot tool failed: {:?}", r.error);
        let keys: Vec<String> = r
            .data
            .as_ref()
            .and_then(|d| d.as_object())
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default();
        eprintln!("[TIMING_TEST] screenshot result data keys: {:?}", keys);
        for expected in [
            "image_base64",
            "data_url",
            "file_path",
            "width",
            "height",
            "format",
            "size",
            "backend",
            "window",
            "macos_permissions",
        ] {
            assert!(keys.iter().any(|k| k == expected), "missing result key {expected}: {keys:?}");
        }
        if let Some(b64) = r
            .data
            .as_ref()
            .and_then(|d| d.get("image_base64"))
            .and_then(|v| v.as_str())
        {
            eprintln!("[TIMING_TEST] base64 length: {} chars", b64.len());
        }
    }

    #[test]
    fn malformed_or_zero_region_is_refused() {
        assert_eq!(ScreenshotTool::capture_region(&serde_json::json!({})), Ok(None));
        assert_eq!(ScreenshotTool::capture_region(&serde_json::json!({"region": null})), Ok(None));
        let region = ScreenshotTool::capture_region(&serde_json::json!({
            "region": { "x": 10, "y": 20, "width": 30, "height": 40 }
        }))
        .expect("valid region");
        assert_eq!(region, Some(crate::types::Rect::new(10, 20, 30, 40)));
        for bad in [
            serde_json::json!({"region": "0,0,0,10"}),
            serde_json::json!({"region": {"x": 0, "y": 0, "width": 10}}),
            serde_json::json!({"region": {"x": 0, "y": 0, "width": 0, "height": 10}}),
        ] {
            assert!(ScreenshotTool::capture_region(&bad).is_err(), "must refuse {bad}");
        }
    }

    #[test]
    fn display_numbers_parse_and_reject_zero() {
        assert_eq!(ScreenshotTool::capture_display(&serde_json::json!({})), Ok(None));
        assert_eq!(
            ScreenshotTool::capture_display(&serde_json::json!({"display": 1})),
            Ok(Some(1))
        );
        assert_eq!(
            ScreenshotTool::capture_display(&serde_json::json!({"display": "2"})),
            Ok(Some(2))
        );
        assert_eq!(ScreenshotTool::capture_display(&serde_json::json!({"display": " "})), Ok(None));
        assert!(ScreenshotTool::capture_display(&serde_json::json!({"display": 0})).is_err());
        assert!(ScreenshotTool::capture_display(&serde_json::json!({"display": -1})).is_err());
        assert!(ScreenshotTool::capture_display(&serde_json::json!({"display": "main"})).is_err());
    }

    #[test]
    fn window_selector_parses_ids_titles_and_blank_placeholders() {
        let none = serde_json::json!({});
        let null = serde_json::json!({"window": null});
        let empty = serde_json::json!({"window": ""});
        let spaces = serde_json::json!({"window": "   "});
        for args in [none, null, empty, spaces] {
            assert_eq!(ScreenshotTool::capture_window(&args), Ok(None), "{args}");
        }
        assert_eq!(
            ScreenshotTool::capture_window(&serde_json::json!({"window": "  #123 "})),
            Ok(Some("#123".to_string()))
        );
        assert_eq!(
            ScreenshotTool::capture_window(&serde_json::json!({"window": " Project Notes "})),
            Ok(Some("Project Notes".to_string()))
        );
        assert_eq!(
            ScreenshotTool::capture_window(&serde_json::json!({"window": 456})),
            Ok(Some("456".to_string()))
        );
        for bad in [
            serde_json::json!({"window": 0}),
            serde_json::json!({"window": -1}),
            serde_json::json!({"window": 1.5}),
            serde_json::json!({"window": false}),
            serde_json::json!({"window": {}}),
            serde_json::json!({"window": []}),
        ] {
            assert!(ScreenshotTool::capture_window(&bad).is_err(), "must refuse {bad}");
        }
    }

    #[test]
    fn window_target_is_mutually_exclusive_with_display_and_region() {
        let window = ScreenshotTool::capture_request(&serde_json::json!({"window": " #123 "}))
            .expect("window request");
        assert_eq!(window.window.as_deref(), Some("#123"));
        assert_eq!(window.display, None);
        assert_eq!(window.region, None);
        assert!(window.include_cursor);
        assert_eq!(window.format, CaptureFormat::Png);

        let display_and_region = ScreenshotTool::capture_request(&serde_json::json!({
            "display": 2,
            "region": { "x": 10, "y": 20, "width": 30, "height": 40 }
        }))
        .expect("display and region still work together");
        assert_eq!(display_and_region.display, Some(2));
        assert_eq!(display_and_region.region, Some(crate::types::Rect::new(10, 20, 30, 40)));
        assert_eq!(display_and_region.window, None);

        for bad in [
            serde_json::json!({"window": "20", "display": 1}),
            serde_json::json!({"window": "20", "region": "0,0,10,10"}),
            serde_json::json!({
                "window": "Project Notes",
                "region": {"x": 0, "y": 0, "width": 10, "height": 10}
            }),
        ] {
            assert!(
                ScreenshotTool::capture_request(&bad).is_err(),
                "must refuse combined target {bad}"
            );
        }
    }

    #[test]
    fn schema_keeps_display_region_and_adds_optional_window() {
        let schema = ScreenshotTool::new().parameters_schema();
        assert_eq!(schema["type"], "object");
        assert_eq!(schema["required"], serde_json::json!([]));
        let properties = schema["properties"].as_object().expect("properties");
        assert_eq!(properties["display"]["type"], "integer");
        assert_eq!(properties["window"]["type"], "string");
        assert_eq!(properties["region"]["type"], "object");
        assert_eq!(
            properties["region"]["required"],
            serde_json::json!(["x", "y", "width", "height"])
        );
        assert_eq!(properties.len(), 3);
    }

    #[test]
    fn legacy_display_and_region_join_still_matches_existing_flags() {
        let args = serde_json::json!({
            "display": 2,
            "region": { "x": 100, "y": 50, "width": 300, "height": 200 }
        });
        assert_eq!(
            ScreenshotTool::invocation_arguments(&args, std::path::Path::new("/tmp/out.png")),
            vec![
                "-x",
                "-C",
                "-D",
                "2",
                "-R",
                "100,50,300,200",
                "/tmp/out.png"
            ]
        );
    }

    #[test]
    fn window_target_joins_to_legacy_window_id_without_crop_or_display_flags() {
        let args = serde_json::json!({"window": "#123"});
        assert_eq!(
            ScreenshotTool::invocation_arguments(&args, std::path::Path::new("/tmp/out.png")),
            vec!["-x", "-C", "-l", "123", "-o", "/tmp/out.png"]
        );
    }

    /// The adapter's structured region becomes `screencapture -R`'s argument.
    ///
    /// This is the join that was missing: the computer adapter has always sent
    /// a region, and the tool always ignored it, so every close-up silently
    /// returned the whole screen — and the caller then mapped those full-screen
    /// pixels as if they were a crop.
    #[test]
    fn the_adapters_region_becomes_a_crop_argument() {
        let args = serde_json::json!({
            "region": { "x": 100, "y": 50, "width": 300, "height": 200 }
        });
        assert_eq!(ScreenshotTool::region_argument(&args).as_deref(), Some("100,50,300,200"));
        // And it reaches the command line the tool really runs, before the
        // destination. Asserted through `invocation_arguments` rather than
        // `capture_arguments`, because the halves each being right is what
        // let this defect live: the parser was fine and the flag builder was
        // fine, and `execute` used neither.
        assert_eq!(
            ScreenshotTool::invocation_arguments(&args, std::path::Path::new("/tmp/out.png")),
            vec!["-x", "-C", "-R", "100,50,300,200", "/tmp/out.png"],
            "the crop flag must be on the command line, not merely parsed"
        );
    }

    /// A whole-screen capture passes no crop flag at all.
    ///
    /// Not `-R 0,0,W,H` with a guessed size: the tool does not know the display
    /// dimensions here, so the honest whole-screen request is the absence of a
    /// rect, which is what `screencapture` treats as the full screen.
    #[test]
    fn a_whole_screen_capture_names_no_region() {
        let argv = ScreenshotTool::invocation_arguments(
            &serde_json::json!({}),
            std::path::Path::new("/tmp/out.png"),
        );
        assert!(!argv.iter().any(|a| a == "-R"), "no region means no crop: {argv:?}");
    }

    /// The string form a model writes by hand is accepted too.
    #[test]
    fn a_region_string_is_understood() {
        let args = serde_json::json!({ "region": " 10, 20 , 30,40 " });
        assert_eq!(ScreenshotTool::region_argument(&args).as_deref(), Some("10,20,30,40"));
    }

    /// No region means the whole screen, not a refusal.
    #[test]
    fn a_screenshot_without_a_region_is_not_cropped() {
        assert_eq!(ScreenshotTool::region_argument(&serde_json::json!({})), None);
    }

    /// A region that cannot be cropped is refused rather than guessed.
    ///
    /// `-R` with a bogus value captures something the caller never asked for.
    /// A close-up of an empty rectangle is a wrong answer delivered
    /// confidently, which is the one outcome worth avoiding here.
    #[test]
    fn a_malformed_region_is_refused() {
        for bad in [
            serde_json::json!({ "region": { "x": 0, "y": 0, "width": 0, "height": 10 } }),
            serde_json::json!({ "region": { "x": 0, "y": 0, "width": -5, "height": 10 } }),
            serde_json::json!({ "region": { "x": 0, "y": 0, "width": 10 } }),
            serde_json::json!({ "region": "0,0,ten,10" }),
            serde_json::json!({ "region": "0,0,0,10" }),
            serde_json::json!({ "region": "0,0,10" }),
        ] {
            assert_eq!(ScreenshotTool::region_argument(&bad), None, "must refuse: {bad}");
        }
    }
}
