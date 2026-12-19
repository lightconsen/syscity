//! Host-platform tool backend seam.
//!
//! Platform adapters issue named tool invocations (screenshots, accessibility,
//! desktop control, AppleScript/PowerShell). The embedding application supplies
//! that execution through [`PlatformBackend`], so the driver crate does not
//! depend on the agent tool registry.

use serde_json::Value;

/// Neutral result of one platform tool invocation.
#[derive(Debug, Clone, Default)]
pub struct ToolResult {
    /// Whether the tool reported success.
    pub success: bool,
    /// Human-readable output.
    pub output: String,
    /// Failure message, when the tool reported one.
    pub error: Option<String>,
    /// Structured payload (screenshots, accessibility data, script envelope).
    pub data: Option<Value>,
}

impl ToolResult {
    /// A successful result with the given output and no data.
    pub fn success(output: impl Into<String>) -> Self {
        Self {
            success: true,
            output: output.into(),
            error: None,
            data: None,
        }
    }

    /// A failed result carrying `error`.
    pub fn error(error: impl Into<String>) -> Self {
        let error = error.into();
        Self {
            success: false,
            output: String::new(),
            error: Some(error),
            data: None,
        }
    }

    /// Attach structured data to this result.
    pub fn with_data(mut self, data: Value) -> Self {
        self.data = Some(data);
        self
    }
}

/// Native platform operation selected by a platform adapter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlatformTool {
    #[cfg(any(target_os = "macos", test))]
    MacosScreenshot,
    #[cfg(any(target_os = "macos", test))]
    MacosAccessibility,
    #[cfg(any(target_os = "macos", test))]
    MacosDesktopControl,
    #[cfg(any(target_os = "macos", test))]
    AppleScript,
    WindowsScreenshot,
    WindowsAccessibility,
    WindowsDesktopControl,
    WindowsClipboard,
    WindowsPowershell,
    X11Screenshot,
    X11Accessibility,
    X11DesktopControl,
    X11Clipboard,
    WaylandScreenshot,
    WaylandAccessibility,
    WaylandDesktopControl,
    WaylandClipboard,
}

/// Run one typed platform operation with JSON arguments.
///
/// `None` means this backend has no implementation for that operation in this
/// build (for example a macOS operation on a non-macOS target). `Some(Err(msg))`
/// means the operation ran or was refused and reported a failure.
#[async_trait::async_trait]
pub trait PlatformBackend: Send + Sync {
    /// Execute `tool` with `args`.
    async fn execute(&self, tool: PlatformTool, args: Value) -> Option<Result<ToolResult, String>>;
}

/// Built-in platform backend serving operations from `platform_tools`.
pub struct NativePlatformBackend {
    workspace_root: std::path::PathBuf,
}

impl NativePlatformBackend {
    /// Build a backend whose temporary/work files live under `workspace_root`.
    pub fn new(workspace_root: impl Into<std::path::PathBuf>) -> Self {
        Self {
            workspace_root: workspace_root.into(),
        }
    }
}

#[async_trait::async_trait]
impl PlatformBackend for NativePlatformBackend {
    #[allow(unreachable_patterns)]
    async fn execute(&self, tool: PlatformTool, args: Value) -> Option<Result<ToolResult, String>> {
        let ctx = crate::platform_tools::ToolContext::default()
            .with_workspace_root(self.workspace_root.clone());
        macro_rules! run_tool {
            ($ty:ty) => {{
                <$ty as crate::platform_tools::Tool>::execute(&<$ty>::new(), args, &ctx).await
            }};
        }
        let result = match tool {
            #[cfg(target_os = "macos")]
            PlatformTool::MacosScreenshot => {
                run_tool!(crate::platform_tools::macos::screenshot::ScreenshotTool)
            }
            #[cfg(target_os = "macos")]
            PlatformTool::MacosAccessibility => {
                run_tool!(crate::platform_tools::macos::accessibility::AccessibilityTool)
            }
            #[cfg(target_os = "macos")]
            PlatformTool::MacosDesktopControl => {
                run_tool!(crate::platform_tools::macos::desktop_control::DesktopControlTool)
            }
            #[cfg(target_os = "macos")]
            PlatformTool::AppleScript => {
                run_tool!(crate::platform_tools::macos::applescript::AppleScriptTool)
            }
            PlatformTool::WindowsScreenshot => {
                run_tool!(crate::platform_tools::windows::screenshot::ScreenshotTool)
            }
            PlatformTool::WindowsAccessibility => {
                run_tool!(crate::platform_tools::windows::accessibility::WindowsAccessibilityTool)
            }
            PlatformTool::WindowsDesktopControl => {
                run_tool!(crate::platform_tools::windows::desktop_control::DesktopControlTool)
            }
            PlatformTool::WindowsClipboard => {
                run_tool!(crate::platform_tools::windows::clipboard::ClipboardTool)
            }
            PlatformTool::WindowsPowershell => {
                run_tool!(crate::platform_tools::windows::powershell::PowerShellTool)
            }
            PlatformTool::X11Screenshot => {
                run_tool!(crate::platform_tools::x11::screenshot::ScreenshotTool)
            }
            PlatformTool::X11Accessibility => {
                run_tool!(crate::platform_tools::x11::accessibility::X11AccessibilityTool)
            }
            PlatformTool::X11DesktopControl => {
                run_tool!(crate::platform_tools::x11::desktop_control::DesktopControlTool)
            }
            PlatformTool::X11Clipboard => {
                run_tool!(crate::platform_tools::x11::clipboard::ClipboardTool)
            }
            PlatformTool::WaylandScreenshot => {
                run_tool!(crate::platform_tools::wayland::screenshot::ScreenshotTool)
            }
            PlatformTool::WaylandAccessibility => {
                run_tool!(crate::platform_tools::wayland::accessibility::WaylandAccessibilityTool)
            }
            PlatformTool::WaylandDesktopControl => {
                run_tool!(crate::platform_tools::wayland::desktop_control::DesktopControlTool)
            }
            PlatformTool::WaylandClipboard => {
                run_tool!(crate::platform_tools::wayland::clipboard::ClipboardTool)
            }
            _ => return None,
        };
        Some(
            result
                .map(|r| ToolResult {
                    success: r.success,
                    output: r.output,
                    error: r.error,
                    data: r.data,
                })
                .map_err(|e| e.to_string()),
        )
    }
}
