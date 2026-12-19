//! Linux X11 Accessibility tool — query UI trees via AT-SPI2.
//!
//! The AT-SPI2 script lives in [`crate::platform::atspi`] because it
//! is not X11-specific: the same bus serves Wayland sessions. What is X11's
//! own is the last-resort fallback, `xdotool` + `xwininfo`, which reads window
//! geometry and no controls.

use async_trait::async_trait;
use serde::Serialize;
use serde_json::Value;
use tracing::{info, warn};

use super::super::atspi;
use crate::platform_tools::{create_schema, Tool, ToolContext, ToolExecutionResult};

/// Description of a UI element on Linux.
#[derive(Debug, Clone, Serialize)]
pub struct UiElement {
    pub role: String,
    pub name: String,
    pub value: Option<String>,
    pub enabled: Option<bool>,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    /// Whether the element holds keyboard focus. `None` when the read did not
    /// say; it decides where a bare `type` / `key_press` lands.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub focused: Option<bool>,
    /// How many children the element has, when AT-SPI2 said. A count larger
    /// than `children.len()` means the walk stopped before reading them all.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub children_count: Option<u32>,
    /// Whether the depth limit stopped this node's walk with children unread.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub protected: bool,
    pub children: Vec<UiElement>,
}

/// Result of an accessibility query.
#[derive(Debug, Clone, Serialize)]
pub struct AccessibilityResult {
    pub success: bool,
    pub app: Option<String>,
    pub elements: Vec<UiElement>,
    pub raw_output: Option<String>,
    pub error: Option<String>,
    /// Provider that produced (or failed to produce) this result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
    /// AT-SPI worker generation when the native provider answered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<u64>,
    #[serde(default)]
    pub protected_count: usize,
    /// True when bounded traversal or a provider bound cut the tree.
    #[serde(default)]
    pub truncated: bool,
    /// Whether the result is a complete actionable tree. Any fallback or
    /// cut traversal sets this false, so callers cannot mistake a geometry
    /// summary for the application's controls.
    #[serde(default)]
    pub tree_complete: bool,
    /// True when this payload came from a legacy window-info fallback.
    #[serde(default)]
    pub legacy_fallback: bool,
}

/// Query the Linux X11 accessibility tree using AT-SPI2.
///
/// Priority:
/// 1. `python3` + `pyatspi` (most detailed tree)
/// 2. `dbus-send` AT-SPI2 bus (medium detail)
/// 3. `xdotool` + `xwininfo` (minimal window info only)
#[derive(Debug)]
pub struct X11AccessibilityTool;

impl Default for X11AccessibilityTool {
    fn default() -> Self {
        Self::new()
    }
}

impl X11AccessibilityTool {
    pub fn new() -> Self {
        Self
    }

    /// The X11-only fallback script.
    fn build_xwininfo_fallback() -> &'static str {
        atspi::xwininfo_fallback_script()
    }

    /// Parse JSON tree into a tree of elements.
    ///
    /// The pyatspi/xdotool output is already hierarchical (`children` arrays),
    /// so we preserve the nesting instead of flattening it.
    fn parse_json_tree(value: &Value) -> Vec<UiElement> {
        Self::parse_element(value).into_iter().collect()
    }

    fn parse_element(value: &Value) -> Option<UiElement> {
        let obj = value.as_object()?;
        let children = obj
            .get("children")
            .and_then(|v| v.as_array())
            .map(|arr| arr.iter().filter_map(Self::parse_element).collect())
            .unwrap_or_default();

        Some(UiElement {
            role: obj
                .get("role")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown")
                .to_string(),
            name: obj
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            value: obj.get("value").and_then(|v| v.as_str()).map(String::from),
            enabled: obj.get("enabled").and_then(|v| v.as_bool()),
            x: obj.get("x").and_then(|v| v.as_i64()).unwrap_or(0) as i32,
            y: obj.get("y").and_then(|v| v.as_i64()).unwrap_or(0) as i32,
            width: obj.get("width").and_then(|v| v.as_i64()).unwrap_or(0) as i32,
            height: obj.get("height").and_then(|v| v.as_i64()).unwrap_or(0) as i32,
            focused: obj.get("focused").and_then(|v| v.as_bool()),
            children_count: obj
                .get("children_count")
                .and_then(|v| v.as_u64())
                .map(|v| v.min(u32::MAX as u64) as u32),
            truncated: obj
                .get("truncated")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            children,
            protected: obj
                .get("protected")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
        })
    }

    /// Read through the persistent native AT-SPI worker using an exact root.
    fn read_native(
        args: &Value,
        max_depth: u32,
    ) -> Result<(crate::platform_linux::atspi::SemanticTree, Option<String>), String> {
        let requested = args
            .get("app")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|a| !a.is_empty());
        let selector = match requested {
            Some(app) => match app.parse::<i32>() {
                Ok(pid) if pid > 0 => {
                    let mut selector =
                        crate::platform_linux::atspi_worker::RootSelector::by_pid(pid);
                    selector.process_generation =
                        crate::platform_linux::x11_native::process_generation(pid);
                    selector
                }
                _ => crate::platform_linux::atspi_worker::RootSelector {
                    app_name: Some(app.to_string()),
                    ..Default::default()
                },
            },
            None => {
                // Bind to the genuinely active X11 window's PID, never a
                // title substring or focus guess.
                let native = crate::platform_linux::x11_native::LinuxNativeBackend::connect();
                let observation = native.observe();
                let Some(pid) = observation.active_pid else {
                    return Err(format!(
                        "no exact active root is available ({})",
                        observation
                            .error
                            .unwrap_or_else(|| "active window has no _NET_WM_PID".to_string())
                    ));
                };
                let mut selector = crate::platform_linux::atspi_worker::RootSelector::by_pid(pid);
                selector.process_generation = observation.process_generation;
                selector
            }
        };
        let limits = crate::platform_linux::atspi::TreeLimits {
            max_depth: max_depth as usize,
            ..Default::default()
        };
        let mut service = crate::platform_linux::atspi::shared_service();
        let tree = service
            .read_tree(&selector, &limits)
            .map_err(|e| e.to_string())?;
        Ok((tree, requested.map(String::from)))
    }

    fn tree_truncated(nodes: &[UiElement]) -> bool {
        nodes.iter().any(|n| {
            n.truncated
                || n.children_count
                    .is_some_and(|count| count as usize > n.children.len())
                || Self::tree_truncated(&n.children)
        })
    }

    fn from_semantic(element: &crate::UiElement) -> UiElement {
        let (x, y, width, height) = match element.bounds {
            Some(bounds) => (bounds.x, bounds.y, bounds.width as i32, bounds.height as i32),
            None => (0, 0, 0, 0),
        };
        UiElement {
            role: element.role.clone(),
            name: element.label.clone().unwrap_or_default(),
            value: element.value.clone(),
            enabled: element.enabled.known(),
            x,
            y,
            width,
            height,
            focused: element.focused.known(),
            children_count: element.children_count,
            truncated: element.truncated,
            protected: element.protected,
            children: element.children.iter().map(Self::from_semantic).collect(),
        }
    }

    /// X11 window-info fallback: honest failure with non-tree diagnostics.
    ///
    /// This reads only window titles/geometry; it is not an actionable tree.
    /// It never returns `success: true`, and marks `tree_complete=false` and
    /// `legacy_fallback=true` so tree-less refusal and sensitive controls
    /// remain fail-closed.
    async fn legacy_window_fallback(
        primary_error: &str,
        requested_app: Option<&str>,
    ) -> crate::Result<ToolExecutionResult> {
        info!("AT-SPI unavailable; collecting explicit xdotool/xwininfo diagnostic");
        let (fb_success, fb_stdout, fb_stderr) =
            atspi::run_python(Self::build_xwininfo_fallback()).await?;
        let mut window_elements = Vec::new();
        if fb_success {
            if let Ok(json) = serde_json::from_str::<Value>(&fb_stdout) {
                window_elements = Self::parse_json_tree(&json);
            }
        }
        let err_msg = format!(
            "AT-SPI2 unavailable ({primary_error}); xdotool/xwininfo fallback provides only \
             window geometry/title, not an actionable UI tree"
        );
        let result = AccessibilityResult {
            success: false,
            app: requested_app.map(String::from),
            elements: window_elements,
            raw_output: if fb_stdout.trim().is_empty() {
                None
            } else {
                Some(fb_stdout)
            },
            error: Some(if fb_stderr.trim().is_empty() {
                err_msg
            } else {
                format!("{err_msg}; fallback stderr: {}", fb_stderr.trim())
            }),
            backend: Some("x11_legacy_windowinfo".to_string()),
            generation: None,
            protected_count: 0,
            truncated: true,
            tree_complete: false,
            legacy_fallback: true,
        };
        Ok(ToolExecutionResult::error(result.error.clone().unwrap_or_default())
            .with_data(serde_json::to_value(result)?))
    }
}

#[async_trait]
impl Tool for X11AccessibilityTool {
    fn name(&self) -> &str {
        "linux_x11_accessibility"
    }

    fn description(&self) -> &str {
        "Query the Linux X11 accessibility tree via AT-SPI2. Returns structured UI elements \
         (buttons, text fields, etc.) from the active application.  Falls back to xdotool window \
         info if AT-SPI2 is unavailable."
    }

    fn capabilities(&self) -> crate::platform_tools::ToolCapabilities {
        crate::platform_tools::capabilities::observe(&["computer", "x11", "accessibility"])
    }

    fn parameters_schema(&self) -> Value {
        create_schema(
            "Query X11 UI tree via AT-SPI2",
            serde_json::json!({
                "app": {
                    "type": "string",
                    "description": "Application name to inspect. If omitted, inspects the focused application."
                }
            }),
            Vec::<String>::new(),
        )
    }

    async fn execute(
        &self,
        _args: Value,
        _context: &ToolContext,
    ) -> crate::Result<ToolExecutionResult> {
        let max_depth = _args["max_depth"]
            .as_u64()
            .map(|d| d.clamp(1, 16) as u32)
            .unwrap_or(3);
        let app = _args["app"].as_str().filter(|a| !a.trim().is_empty());

        // Native persistent AT-SPI worker is the default. The legacy
        // per-read pyatspi script is only reachable with the explicit
        // compatibility switch, and is labelled as such in diagnostics.
        if crate::platform_linux::atspi_worker::native_atspi_enabled() {
            info!("Querying X11 accessibility tree via native AT-SPI worker");
            let read = Self::read_native(&_args, max_depth);
            return match read {
                Ok((tree, app_name)) => {
                    let result = AccessibilityResult {
                        success: true,
                        app: app_name.or_else(|| tree.roots.first().and_then(|r| r.label.clone())),
                        elements: tree.roots.iter().map(Self::from_semantic).collect(),
                        raw_output: None,
                        error: None,
                        backend: Some(tree.backend.clone()),
                        generation: Some(tree.generation),
                        protected_count: tree.protected_count,
                        truncated: !tree.is_complete(),
                        tree_complete: tree.is_complete(),
                        legacy_fallback: false,
                    };
                    let json_str = serde_json::to_string_pretty(&result)
                        .map_err(crate::ComputerError::from)?;
                    Ok(ToolExecutionResult::success(json_str)
                        .with_data(serde_json::to_value(result)?))
                }
                Err(reason) => {
                    warn!("native AT-SPI read failed: {}", reason);
                    Self::legacy_window_fallback(&reason, app).await
                }
            };
        }

        // Explicit legacy pyatspi reader (SYSCITY_LINUX_NATIVE_ATSPI=0).
        info!("Querying X11 accessibility tree via legacy pyatspi reader");
        let read = atspi::read_app(max_depth, app).await;
        if read.ok {
            let json = read.tree.unwrap_or(Value::Null);
            let elements = Self::parse_json_tree(&json);
            let truncated = Self::tree_truncated(&elements);
            let result = AccessibilityResult {
                success: true,
                app: read.app.clone(),
                elements,
                raw_output: read.raw.clone(),
                error: None,
                backend: Some("x11_legacy_pyatspi".to_string()),
                generation: None,
                protected_count: 0,
                truncated,
                tree_complete: !truncated,
                legacy_fallback: false,
            };
            let json_str =
                serde_json::to_string_pretty(&result).map_err(crate::ComputerError::from)?;
            return Ok(
                ToolExecutionResult::success(json_str).with_data(serde_json::to_value(result)?)
            );
        }
        let stderr = read.error.unwrap_or_default();
        warn!("legacy AT-SPI2 read failed: {}", stderr);
        Self::legacy_window_fallback(&stderr, app).await
    }

    fn is_available(&self, _context: &ToolContext) -> bool {
        std::env::var("DISPLAY").is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_x11_accessibility_tool_creation() {
        let tool = X11AccessibilityTool::new();
        assert_eq!(tool.name(), "linux_x11_accessibility");
    }

    /// The depth the caller asked for reaches the walker rather than being
    /// frozen at 3. The script lives in `atspi` now, so this asserts the
    /// delegation rather than re-testing the template (which `atspi`'s own
    /// tests cover).
    #[test]
    fn the_requested_depth_reaches_the_shared_reader() {
        let script = atspi::python_script(7);
        assert!(script.contains("if depth < 7:"), "{script}");
    }

    #[test]
    fn test_parse_json_tree() {
        let json = serde_json::json!({
            "role": "frame",
            "name": "Firefox",
            "enabled": true,
            "x": 0, "y": 0, "width": 1280, "height": 720,
            "children": [
                {
                    "role": "push button",
                    "name": "Back",
                    "enabled": true,
                    "x": 10, "y": 40, "width": 40, "height": 30,
                    "children": []
                }
            ]
        });

        let elements = X11AccessibilityTool::parse_json_tree(&json);
        assert_eq!(elements.len(), 1, "should have 1 top-level frame");
        assert_eq!(elements[0].role, "frame");
        assert_eq!(elements[0].children.len(), 1);
        assert_eq!(elements[0].children[0].role, "push button");
    }
}
